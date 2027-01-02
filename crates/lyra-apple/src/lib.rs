//! Apple Music catalog client over blocking [`ureq`].
//!
//! Talks to `amp-api.music.apple.com` with the web player's developer JWT. A media-user-token
//! is sent only when the caller has one. Tokens are never written to logs.

#![forbid(unsafe_code)]

pub mod activity;
mod album_views;
mod artist_views;
mod browse;
mod favorites;
mod folders;
mod library_artists;
mod library_write;
mod locale;
mod lyrics;
mod map;
mod paging;
mod pins;
mod playlists;
mod profile;
mod radio;
mod text;
mod token;
mod wire;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lyra_core::net;
use lyra_core::{
    Album, AlbumCore, AlbumDetails, Artist, BrowseHome, CancelToken, Catalog, Credentials,
    FavoriteState, Genre, GenreDetail, Item, Lyrics, MotionCover, MotionTarget, Playlist,
    SearchResults, SearchSuggestions, Shelf, StationGenre, Track,
};
use serde::de::DeserializeOwned;

use wire::{
    ApiPage, RawChartsEnvelope, RawLyricsItem, RawResource, RawSearchEnvelope, RawStorefront,
};

pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const API_BASE: &str = "https://amp-api.music.apple.com";
const RECENTLY_ADDED_PATH: &str = "/v1/me/library/recently-added";
const RECENTLY_PLAYED_PATH: &str = "/v1/me/recent/played";
const RECENTLY_PLAYED_TYPES: &str =
    "albums,library-albums,playlists,library-playlists,stations,artists";
const MAX_HOME_REC_PAGES: usize = 4;
const HOME_REC_QUERY: &[(&str, &str)] = &[
    ("name", "listen-now"),
    ("platform", "web"),
    ("format[resources]", "map"),
    ("timezone", "+00:00"),
    (
        "displayFilter[kind]",
        "MusicCircleCoverShelf,MusicCoverGrid,MusicCoverShelf,MusicNotesHeroShelf",
    ),
    (
        "types",
        "albums,artists,library-albums,library-playlists,music-videos,playlists,songs,stations",
    ),
    ("with", "library"),
    ("include[albums]", "artists"),
    ("include[library-playlists]", "catalog"),
    ("include[personal-recommendation]", "primary-content"),
    ("omit[resource]", "autos"),
];
const MAX_REC_CONTENTS_PAGES: usize = 2;
const MAX_REC_EXPAND_REQUESTS: usize = 12;
const MAX_RECENTLY_PLAYED_PAGES: usize = 2;
const JSON_BODY_LIMIT: u64 = 16 * 1024 * 1024;
const ALBUM_INCLUDE: &str = "tracks,artists,library";
const ALBUM_SONG_INCLUDE: &str = "artists,library";
const PLAYLIST_INCLUDE: &str = "tracks,library";
// Asking Apple for `albums` on 100 playlist songs adds multi-second server latency;
// song attributes already carry `albumName` and album clicks resolve IDs on demand.
const PLAYLIST_SONG_INCLUDE: &str = "artists,library";
/// Enough for 100,000 songs, the most Apple keeps in one library.
const MAX_PAGES: usize = 1000;
/// Apple sends `tags` only when asked. They mark Favorite Songs, whatever its title.
const PLAYLIST_TAGS: (&str, &str) = ("extend[library-playlists]", "tags");
const MAX_ATTEMPTS: u32 = 3;
const RETRY_CAP: Duration = Duration::from_secs(30);
/// How long a connection is kept open for the next request.
const MAX_IDLE: Duration = Duration::from_secs(15);
const MAX_REC_EXPAND_WORKERS: usize = 4;

const GENRES_TTL: Duration = Duration::from_secs(30 * 60);
const STATION_GENRES_TTL: Duration = Duration::from_secs(15 * 60);
const RECOMMENDATIONS_TTL: Duration = Duration::from_secs(2 * 60);
const ARTIST_ALBUMS_TTL: Duration = Duration::from_secs(10 * 60);
const ARTIST_ALBUMS_CAP: usize = 64;
const ARTIST_TOP_SONGS_TTL: Duration = Duration::from_secs(10 * 60);
const ARTIST_TOP_SONGS_CAP: usize = 64;
const ARTIST_TOP_SONGS_TRACK_LIMIT: usize = 50;
const ARTIST_TOP_SONGS_MAX_PAGES: usize = 3;
const LYRICS_TTL: Duration = Duration::from_secs(30 * 60);
const LYRICS_CAP: usize = 64;

thread_local! {
    static RETRIES_BLOCKED: Cell<bool> = const { Cell::new(false) };
    static SEARCH_CANCEL: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

/// Catalog retries sleep. The UI thread must not. Workers leave this unset.
pub fn forbid_retries_on_this_thread() {
    RETRIES_BLOCKED.set(true);
}

fn retries_blocked() -> bool {
    RETRIES_BLOCKED.with(Cell::get)
}

struct SearchCancelGuard(Option<CancelToken>);

impl SearchCancelGuard {
    fn set(cancel: CancelToken) -> Self {
        let previous = SEARCH_CANCEL.with(|slot| slot.borrow_mut().replace(cancel));
        Self(previous)
    }
}

impl Drop for SearchCancelGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        SEARCH_CANCEL.with(|slot| *slot.borrow_mut() = previous);
    }
}

fn search_cancelled() -> bool {
    SEARCH_CANCEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    })
}

/// Spawns a scoped worker thread that inherits the caller's retry-blocking policy.
pub(crate) fn spawn_inheriting<'scope, 'env, F, T>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    f: F,
) -> std::thread::ScopedJoinHandle<'scope, T>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    let blocked = retries_blocked();
    scope.spawn(move || {
        if blocked {
            forbid_retries_on_this_thread();
        }
        f()
    })
}

/// Spawns an owned worker thread that inherits the caller's retry-blocking policy.
fn spawn_owned_inheriting<F, T>(f: F) -> std::thread::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let blocked = retries_blocked();
    std::thread::spawn(move || {
        if blocked {
            forbid_retries_on_this_thread();
        }
        f()
    })
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct CredsState {
    creds: Credentials,
    /// Parsed `exp` claim of `creds.developer_token`.
    developer_token_exp: Option<u64>,
    /// Pre-formatted `"Bearer <jwt>"`, validated once on set to avoid per-request allocs/scans.
    authorization: Arc<str>,
    /// Pre-validated `Media-User-Token` header value (`None` when signed out).
    media_user_token: Option<Arc<str>>,
    dev_header_safe: bool,
    mut_header_safe: bool,
}

struct AuthHeaders {
    authorization: Arc<str>,
    media_user_token: Option<Arc<str>>,
}

impl CredsState {
    fn new(creds: Credentials) -> Self {
        let developer_token_exp = token::jwt_exp(&creds.developer_token);
        let dev_header_safe = header_safe(&creds.developer_token);
        let mut_header_safe =
            creds.media_user_token.is_empty() || header_safe(&creds.media_user_token);
        let authorization = if creds.developer_token.is_empty() {
            Arc::from("")
        } else {
            Arc::from(format!("Bearer {}", creds.developer_token))
        };
        let media_user_token = (!creds.media_user_token.is_empty())
            .then(|| Arc::from(creds.media_user_token.as_str()));
        Self {
            creds,
            developer_token_exp,
            authorization,
            media_user_token,
            dev_header_safe,
            mut_header_safe,
        }
    }

    fn set_developer_token(&mut self, jwt: String) {
        self.developer_token_exp = token::jwt_exp(&jwt);
        self.dev_header_safe = header_safe(&jwt);
        self.authorization = Arc::from(format!("Bearer {jwt}"));
        self.creds.developer_token = jwt;
    }

    fn clear_session(&mut self) {
        self.creds.developer_token.clear();
        self.creds.media_user_token.clear();
        self.developer_token_exp = None;
        self.authorization = Arc::from("");
        self.media_user_token = None;
        self.dev_header_safe = false;
        self.mut_header_safe = true;
    }

    fn auth_headers(&self, require_user: bool) -> lyra_core::Result<AuthHeaders> {
        if !self.dev_header_safe {
            return Err(lyra_core::Error::Other("invalid developer token".into()));
        }
        if !self.mut_header_safe || (require_user && self.media_user_token.is_none()) {
            return Err(lyra_core::Error::Unauthorized);
        }
        Ok(AuthHeaders {
            authorization: Arc::clone(&self.authorization),
            media_user_token: self.media_user_token.clone(),
        })
    }
}

struct Timed<K, V> {
    key: K,
    value: V,
    at: Instant,
}

#[derive(Clone, Default)]
struct MappedRecommendations {
    shelves: Arc<[Shelf]>,
    top_picks_id: Option<Arc<str>>,
    made_for_you: Arc<[Playlist]>,
}

type PairKey = (String, String);
type CachedRecommendations = Timed<PairKey, MappedRecommendations>;
type CachedGenres = Timed<PairKey, Arc<[Genre]>>;
type CachedArtistContext = Timed<PairKey, Arc<ArtistContext>>;
type CachedArtistTopSongs = Timed<PairKey, Arc<[Track]>>;
type CachedLyrics = Timed<PairKey, Option<Arc<Lyrics>>>;

#[derive(Default)]
struct ArtistContext {
    albums: Arc<[Album]>,
    top_songs: Arc<[Track]>,
}

#[derive(Default)]
struct CatalogCache {
    generation: u64,
    genres: Option<CachedGenres>,
    station_genres: Option<Timed<String, Arc<[StationGenre]>>>,
    recommendations_epoch: u64,
    recommendations: Option<CachedRecommendations>,
    artist_context: Vec<CachedArtistContext>,
    artist_top_songs: Vec<CachedArtistTopSongs>,
    lyrics: Vec<CachedLyrics>,
}

impl CatalogCache {
    fn invalidate_recommendations(&mut self) {
        self.recommendations_epoch = self.recommendations_epoch.wrapping_add(1);
        self.recommendations = None;
    }

    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.genres = None;
        self.station_genres = None;
        self.invalidate_recommendations();
        self.artist_context.clear();
        self.artist_top_songs.clear();
        self.lyrics.clear();
    }
}

fn lru_get<V: Clone>(
    entries: &mut Vec<Timed<(String, String), V>>,
    k0: &str,
    k1: &str,
    ttl: Duration,
) -> Option<V> {
    let pos = entries
        .iter()
        .position(|e| e.key.0 == k0 && e.key.1 == k1)?;
    if entries[pos].at.elapsed() >= ttl {
        entries.remove(pos);
        return None;
    }
    let val = entries[pos].value.clone();
    if pos + 1 < entries.len() {
        let entry = entries.remove(pos);
        entries.push(entry);
    }
    Some(val)
}

fn lru_put<V>(
    entries: &mut Vec<Timed<(String, String), V>>,
    k0: &str,
    k1: &str,
    value: V,
    cap: usize,
) {
    if let Some(pos) = entries.iter().position(|e| e.key.0 == k0 && e.key.1 == k1) {
        entries.remove(pos);
    } else if entries.len() >= cap {
        entries.remove(0);
    }
    entries.push(Timed {
        key: (k0.to_string(), k1.to_string()),
        value,
        at: Instant::now(),
    });
}

type TokenListener = Box<dyn Fn(&str) + Send + Sync>;

struct Inner {
    agent: ureq::Agent,
    creds: Mutex<CredsState>,
    /// Apple refused the signed-in session; the next credentials clear this.
    session_ended: AtomicBool,
    on_token_renewed: OnceLock<TokenListener>,
    /// The web token a test's Apple gives next; without one it gives the same again.
    #[cfg(test)]
    next_token: Mutex<Option<String>>,
    #[cfg(test)]
    persist_locale_cache: AtomicBool,
    storefront_lock: Mutex<()>,
    locale: Mutex<Option<locale::Cache>>,
    cache: Mutex<CatalogCache>,
    #[cfg(test)]
    api_base: String,
}

/// Blocking Apple Music catalog. Clone is cheap (`Arc` inside).
#[derive(Clone)]
pub struct AppleMusic {
    inner: Arc<Inner>,
}

/// Why an account mutation failed, preserving whether Apple may have applied it.
#[derive(Debug)]
pub(crate) enum SendFailure {
    /// The request definitely did not apply: it failed before sending or Apple replied with a
    /// definitive non-2xx status.
    Definitive(lyra_core::Error),
    /// The request was sent, but no trustworthy response was received (including a gateway
    /// timeout), so its outcome is unknown.
    Ambiguous(lyra_core::Error),
}

impl SendFailure {
    fn into_error(self) -> lyra_core::Error {
        match self {
            Self::Definitive(err) | Self::Ambiguous(err) => err,
        }
    }
}

struct SendAnswer {
    status: u16,
    retry_after: Option<Duration>,
    body: Result<Vec<u8>, lyra_core::Error>,
}

impl std::fmt::Debug for AppleMusic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppleMusic")
            .field("credentials", &self.credentials())
            .finish()
    }
}

impl AppleMusic {
    pub fn new(creds: Credentials) -> Self {
        Self {
            inner: Arc::new(Inner {
                agent: agent(),
                creds: Mutex::new(CredsState::new(creds)),
                session_ended: AtomicBool::new(false),
                on_token_renewed: OnceLock::new(),
                #[cfg(test)]
                next_token: Mutex::new(None),
                #[cfg(test)]
                persist_locale_cache: AtomicBool::new(false),
                storefront_lock: Mutex::new(()),
                locale: Mutex::new(None),
                cache: Mutex::new(CatalogCache::default()),
                #[cfg(test)]
                api_base: API_BASE.to_string(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_base(creds: Credentials, api_base: String, agent: ureq::Agent) -> Self {
        Self {
            inner: Arc::new(Inner {
                agent,
                creds: Mutex::new(CredsState::new(creds)),
                session_ended: AtomicBool::new(false),
                on_token_renewed: OnceLock::new(),
                #[cfg(test)]
                next_token: Mutex::new(None),
                #[cfg(test)]
                persist_locale_cache: AtomicBool::new(false),
                storefront_lock: Mutex::new(()),
                locale: Mutex::new(None),
                cache: Mutex::new(CatalogCache::default()),
                api_base,
            }),
        }
    }

    fn api_base(&self) -> &str {
        #[cfg(test)]
        {
            &self.inner.api_base
        }
        #[cfg(not(test))]
        {
            API_BASE
        }
    }

    fn is_custom_test_base(&self) -> bool {
        #[cfg(test)]
        {
            self.inner.api_base != API_BASE
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn locale_cache_allowed(&self) -> bool {
        #[cfg(test)]
        {
            self.inner.persist_locale_cache.load(Ordering::Acquire) || !self.is_custom_test_base()
        }
        #[cfg(not(test))]
        {
            !self.is_custom_test_base()
        }
    }

    #[cfg(test)]
    pub(crate) fn use_persisted_locale_cache(&self) {
        self.inner
            .persist_locale_cache
            .store(true, Ordering::Release);
    }

    fn absolute_url(&self, url_or_path: &str) -> String {
        let base = self.api_base();
        let trimmed = url_or_path.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            #[cfg(test)]
            if base != API_BASE
                && let Some(rest) = trimmed.strip_prefix(API_BASE)
            {
                return format!("{base}{rest}");
            }
            trimmed.to_string()
        } else if trimmed.starts_with('/') {
            format!("{base}{trimmed}")
        } else {
            format!("{base}/{trimmed}")
        }
    }

    fn url_allowed(&self, url: &str) -> bool {
        #[cfg(test)]
        if self.inner.api_base != API_BASE {
            return url.starts_with(&self.inner.api_base)
                && url
                    .as_bytes()
                    .get(self.inner.api_base.len())
                    .is_none_or(|&b| matches!(b, b'/' | b'?' | b'#'));
        }
        api_host_allowed(url)
    }

    /// Scrapes music.apple.com for the web developer JWT and caches it in
    /// `~/.cache/lyra/devtoken.json` until an hour before `exp`. Works signed out.
    pub fn fetch_developer_token() -> lyra_core::Result<String> {
        token::fetch_developer_token()
    }

    pub fn set_credentials(&self, creds: Credentials) {
        {
            let mut state = lock(&self.inner.creds);
            *state = CredsState::new(creds);
            self.inner.session_ended.store(false, Ordering::Release);
        }
        *lock(&self.inner.locale) = None;
        lock(&self.inner.cache).clear();
    }

    /// Whether Apple refused the session these credentials belonged to. They are gone then.
    pub fn session_ended(&self) -> bool {
        self.inner.session_ended.load(Ordering::Acquire)
    }

    /// Calls `f` with each new web token this client gets, for others that keep a copy of it.
    /// Set it once.
    pub fn on_token_renewed(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.inner.on_token_renewed.set(Box::new(f));
    }

    pub fn clear_cache(&self) {
        lock(&self.inner.cache).clear();
    }

    pub fn credentials(&self) -> Credentials {
        lock(&self.inner.creds).creds.clone()
    }

    pub(crate) fn is_signed_in(&self) -> bool {
        lock(&self.inner.creds).media_user_token.is_some()
    }

    /// `GET /v1/me/storefront` → `"us"`. Also caches the storefront's language tag so the
    /// first catalog call does not need a second round-trip to `GET /v1/storefronts/{id}`.
    pub fn account_storefront(&self) -> lyra_core::Result<String> {
        self.require_user()?;
        let page: ApiPage<RawStorefront> = self.get_api_typed("/v1/me/storefront")?;
        let sf = page.data.first().ok_or(lyra_core::Error::NotFound)?;
        let code = sf.id.clone().ok_or(lyra_core::Error::NotFound)?;
        let encoded = encode_segment(&code);
        let fallback = locale::fallback_language(&encoded);
        let tag =
            locale::language_from_storefront(locale::system_language_tag(), fallback, Some(sf));
        if !tag.is_empty() {
            if self.locale_cache_allowed() && Self::storefront_has_language_metadata(sf) {
                locale::remember_storefront_language(&encoded, &tag);
            }
            *lock(&self.inner.locale) = Some(locale::Cache {
                storefront: encoded,
                tag,
            });
        }
        Ok(code)
    }

    fn storefront_has_language_metadata(sf: &RawStorefront) -> bool {
        sf.attributes
            .default_language_tag
            .as_deref()
            .is_some_and(|tag| !tag.trim().is_empty())
            || !sf.attributes.supported_language_tags.is_empty()
    }

    fn require_user(&self) -> lyra_core::Result<()> {
        if self.is_signed_in() {
            Ok(())
        } else {
            Err(lyra_core::Error::Unauthorized)
        }
    }

    /// Fetches a catalog artist page, retrying once with the public extensions if a signed-in
    /// account-only extension (`inFavorites`) is rejected.
    pub(crate) fn artist_page(
        &self,
        path: &str,
        mut query: Vec<(&str, &str)>,
        signed_in: bool,
    ) -> lyra_core::Result<(ApiPage<RawResource>, bool)> {
        query.push(("extend", artist_views::extend(signed_in)));
        match self.get_catalog_typed::<ApiPage<RawResource>>(path, &query) {
            Ok(page) => Ok((page, false)),
            Err(err)
                if signed_in
                    && matches!(
                        &err,
                        lyra_core::Error::Network(message) if message == "HTTP 400"
                    ) =>
            {
                if let Some(extend) = query.last_mut() {
                    *extend = ("extend", artist_views::EXTEND);
                }
                let page = self.get_catalog_typed(path, &query)?;
                Ok((page, true))
            }
            Err(err) => Err(err),
        }
    }

    /// Reads only an artist's account favourite mark through the same authorized catalog
    /// artist request/fallback flow used by the artist page.
    fn catalog_artist_favorite_state(&self, id: &str) -> lyra_core::Result<FavoriteState> {
        if !self.is_signed_in() {
            return Ok(FavoriteState::Unknown);
        }
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let path = format!("/v1/catalog/{sf}/artists/{id}");
        let (page, public_fallback) = self.artist_page(&path, Vec::new(), true)?;
        let resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let mut artist = map::into_artist(resource).ok_or(lyra_core::Error::NotFound)?;
        reconcile_artist_favorite(&mut artist, !public_fallback);
        Ok(artist.favorite)
    }

    fn library_artist_favorite_state(
        &self,
        catalog_id: &str,
    ) -> lyra_core::Result<Option<FavoriteState>> {
        match self.catalog_artist_favorite_state(catalog_id) {
            Ok(state) => Ok(Some(state)),
            Err(err)
                if matches!(
                    err,
                    lyra_core::Error::SessionExpired | lyra_core::Error::Unauthorized
                ) =>
            {
                Err(err)
            }
            Err(err) => {
                log::debug!("library artist favorite unavailable for {catalog_id}: {err}");
                Ok(None)
            }
        }
    }

    pub(crate) fn storefront(&self) -> lyra_core::Result<String> {
        let check = || {
            let state = lock(&self.inner.creds);
            let signed_in = state.media_user_token.is_some();
            if !state.creds.storefront.trim().is_empty() || !signed_in {
                Some(locale::resolve_storefront(
                    &state.creds.storefront,
                    signed_in,
                    None,
                ))
            } else {
                None
            }
        };
        if let Some(res) = check() {
            return res;
        }
        let _guard = lock(&self.inner.storefront_lock);
        if let Some(res) = check() {
            return res;
        }
        let code = self.account_storefront()?;
        {
            let mut state = lock(&self.inner.creds);
            if state.creds.storefront.trim().is_empty() {
                state.creds.storefront = code.clone();
            }
        }
        locale::resolve_storefront(&code, true, Some(&code))
    }

    pub(crate) fn locale_tag(&self) -> lyra_core::Result<String> {
        let storefront = self.storefront()?;
        let check = || {
            lock(&self.inner.locale)
                .as_ref()
                .filter(|c| c.storefront == storefront)
                .map(|c| c.tag.clone())
        };
        if let Some(tag) = check() {
            return Ok(tag);
        }
        let _guard = lock(&self.inner.storefront_lock);
        if let Some(tag) = check() {
            return Ok(tag);
        }
        if self.locale_cache_allowed()
            && let Some(tag) = locale::cached_storefront_language(&storefront)
        {
            *lock(&self.inner.locale) = Some(locale::Cache {
                storefront,
                tag: tag.clone(),
            });
            return Ok(tag);
        }
        let (tag, confirmed) = self.lookup_language(&storefront);
        if confirmed && self.locale_cache_allowed() {
            locale::remember_storefront_language(&storefront, &tag);
        }
        *lock(&self.inner.locale) = Some(locale::Cache {
            storefront,
            tag: tag.clone(),
        });
        Ok(tag)
    }

    fn lookup_language(&self, storefront: &str) -> (String, bool) {
        let system = locale::system_language_tag();
        let fallback = locale::fallback_language(storefront);
        match self.get_query_typed::<ApiPage<RawStorefront>>(
            &format!("/v1/storefronts/{storefront}"),
            &[],
        ) {
            Ok(page) => {
                let sf = page.data.first();
                let confirmed = sf.is_some_and(Self::storefront_has_language_metadata);
                (
                    locale::language_from_storefront(system, fallback, sf),
                    confirmed,
                )
            }
            Err(err) => {
                log::warn!("storefront language unavailable: {err}");
                (locale::pick_language(system, fallback, &[]), false)
            }
        }
    }

    /// Gets the next web token if the one in use has run out.
    pub fn renew_web_token(&self) -> lyra_core::Result<()> {
        self.auth_headers(false).map(drop)
    }

    /// The web token belongs to Apple's web player, not to the account: it runs out every few
    /// weeks and anyone can get the next one, so its end never ends the user's session.
    fn auth_headers(&self, require_user: bool) -> lyra_core::Result<AuthHeaders> {
        {
            let state = lock(&self.inner.creds);
            if stored_token_reusable(&state, token::unix_now()) {
                return state.auth_headers(require_user);
            }
            if require_user && state.media_user_token.is_none() {
                return Err(lyra_core::Error::Unauthorized);
            }
        }
        let jwt = self.fetch_web_token(None)?;
        let mut state = lock(&self.inner.creds);
        let renewed = !stored_token_reusable(&state, token::unix_now());
        if renewed {
            state.set_developer_token(jwt.clone());
        }
        let headers = state.auth_headers(require_user);
        drop(state);
        if renewed && let Some(tell) = self.inner.on_token_renewed.get() {
            tell(&jwt);
        }
        headers
    }

    /// A web token, other than `refused` if Apple has another one.
    fn fetch_web_token(&self, refused: Option<&str>) -> lyra_core::Result<String> {
        #[cfg(test)]
        if self.is_custom_test_base() {
            let next = lock(&self.inner.next_token).clone();
            return Ok(next.unwrap_or_else(|| refused.unwrap_or_default().to_owned()));
        }
        token::fetch_developer_token_with(&self.inner.agent, refused)
    }

    /// New headers after Apple answered `used` with 401, if the web token was the reason. `None`
    /// when Apple has no other token to give: it refused the session.
    fn after_refusal(&self, used: &AuthHeaders) -> lyra_core::Result<Option<AuthHeaders>> {
        let same_account = |state: &CredsState| state.media_user_token == used.media_user_token;
        {
            let state = lock(&self.inner.creds);
            if !same_account(&state) {
                return Ok(None);
            }
            if state.authorization != used.authorization {
                return state.auth_headers(false).map(Some); // renewed meanwhile
            }
        }
        let refused = used.authorization.trim_start_matches("Bearer ");
        let jwt = self.fetch_web_token(Some(refused))?;
        if jwt == refused {
            return Ok(None);
        }
        let headers = {
            let mut state = lock(&self.inner.creds);
            if !same_account(&state) {
                return Ok(None);
            }
            state.set_developer_token(jwt.clone());
            state.auth_headers(false)?
        };
        log::info!("Apple refused the web token; continuing with a new one");
        if let Some(tell) = self.inner.on_token_renewed.get() {
            tell(&jwt);
        }
        Ok(Some(headers))
    }

    /// Ends the session Apple refused. False when another one has replaced it since the
    /// request was sent with `used`.
    fn drop_user_session(&self, used: &AuthHeaders) -> bool {
        let mut state = lock(&self.inner.creds);
        if state.creds.developer_token.is_empty() && state.creds.media_user_token.is_empty() {
            return true;
        }
        if state.authorization != used.authorization
            || state.media_user_token != used.media_user_token
        {
            return false;
        }
        state.clear_session();
        self.inner.session_ended.store(true, Ordering::Release);
        drop(state);
        lock(&self.inner.cache).clear();
        true
    }

    // ── Cache accessors ──────────────────────────────────────────────────────

    pub(crate) fn cached_genres(&self, sf: &str, tag: &str) -> Option<Vec<Genre>> {
        let shared = {
            let cache = lock(&self.inner.cache);
            let e = cache.genres.as_ref()?;
            (e.key.0 == sf && e.key.1 == tag && e.at.elapsed() < GENRES_TTL)
                .then(|| Arc::clone(&e.value))?
        };
        Some(shared.to_vec())
    }

    pub(crate) fn cached_genre(&self, sf: &str, tag: &str, id: &str) -> Option<Genre> {
        let shared = {
            let cache = lock(&self.inner.cache);
            let e = cache.genres.as_ref()?;
            (e.key.0 == sf && e.key.1 == tag && e.at.elapsed() < GENRES_TTL)
                .then(|| Arc::clone(&e.value))?
        };
        shared.iter().find(|g| g.id == id).cloned()
    }

    pub(crate) fn cache_genres(&self, sf: &str, tag: &str, genres: &[Genre]) {
        let shared: Arc<[Genre]> = genres.to_vec().into();
        lock(&self.inner.cache).genres = Some(Timed {
            key: (sf.to_string(), tag.to_string()),
            value: shared,
            at: Instant::now(),
        });
    }

    pub(crate) fn cached_station_genres(&self, sf: &str) -> Option<Vec<StationGenre>> {
        let shared = {
            let cache = lock(&self.inner.cache);
            let e = cache.station_genres.as_ref()?;
            (e.key == sf && e.at.elapsed() < STATION_GENRES_TTL).then(|| Arc::clone(&e.value))?
        };
        Some(shared.to_vec())
    }

    pub(crate) fn cache_station_genres(&self, sf: &str, genres: &[StationGenre]) {
        let shared: Arc<[StationGenre]> = genres.to_vec().into();
        lock(&self.inner.cache).station_genres = Some(Timed {
            key: sf.to_string(),
            value: shared,
            at: Instant::now(),
        });
    }

    fn cached_recommendations(&self, sf: &str, tag: &str) -> Option<MappedRecommendations> {
        let cache = lock(&self.inner.cache);
        let e = cache.recommendations.as_ref()?;
        (e.key.0 == sf && e.key.1 == tag && e.at.elapsed() < RECOMMENDATIONS_TTL)
            .then(|| e.value.clone())
    }

    fn cache_recommendations(&self, epoch: u64, sf: &str, tag: &str, recs: MappedRecommendations) {
        let mut cache = lock(&self.inner.cache);
        if cache.recommendations_epoch != epoch {
            return;
        }
        cache.recommendations = Some(Timed {
            key: (sf.to_string(), tag.to_string()),
            value: recs,
            at: Instant::now(),
        });
    }

    fn cached_artist_context(&self, sf: &str, artist_id: &str) -> Option<Arc<ArtistContext>> {
        lru_get(
            &mut lock(&self.inner.cache).artist_context,
            sf,
            artist_id,
            ARTIST_ALBUMS_TTL,
        )
    }

    fn cache_artist_context(
        &self,
        generation: u64,
        sf: &str,
        artist_id: &str,
        ctx: Arc<ArtistContext>,
    ) {
        let mut cache = lock(&self.inner.cache);
        if cache.generation != generation {
            return;
        }
        lru_put(
            &mut cache.artist_context,
            sf,
            artist_id,
            ctx,
            ARTIST_ALBUMS_CAP,
        );
    }

    fn cached_artist_top_songs(&self, sf: &str, artist_id: &str) -> Option<Arc<[Track]>> {
        lru_get(
            &mut lock(&self.inner.cache).artist_top_songs,
            sf,
            artist_id,
            ARTIST_TOP_SONGS_TTL,
        )
    }

    fn cache_artist_top_songs(&self, sf: &str, artist_id: &str, tracks: Arc<[Track]>) {
        lru_put(
            &mut lock(&self.inner.cache).artist_top_songs,
            sf,
            artist_id,
            tracks,
            ARTIST_TOP_SONGS_CAP,
        );
    }

    fn cached_lyrics(&self, sf: &str, track_id: &str) -> Option<Option<Arc<Lyrics>>> {
        lru_get(
            &mut lock(&self.inner.cache).lyrics,
            sf,
            track_id,
            LYRICS_TTL,
        )
    }

    fn cache_lyrics(&self, sf: &str, track_id: &str, lyrics: Option<Arc<Lyrics>>) {
        lru_put(
            &mut lock(&self.inner.cache).lyrics,
            sf,
            track_id,
            lyrics,
            LYRICS_CAP,
        );
    }

    // ── HTTP transport & typed/streaming pagination ──────────────────────────

    fn refused_session_error(&self, auth: &AuthHeaders) -> lyra_core::Error {
        if self.drop_user_session(auth) {
            lyra_core::Error::SessionExpired
        } else {
            lyra_core::Error::Other("Your account changed. Try again.".into())
        }
    }

    fn check_status(
        &self,
        auth: &AuthHeaders,
        status: u16,
        retry_after: Option<Duration>,
    ) -> lyra_core::Result<()> {
        if status == 401 {
            return Err(self.refused_session_error(auth));
        }
        if let Some(err) = map_http_status(status, retry_after) {
            return Err(err);
        }
        Ok(())
    }

    fn fetch_bytes(&self, url: &str, query: &[(&str, &str)]) -> lyra_core::Result<Vec<u8>> {
        self.fetch_bytes_deferred(url, query)
            .map_err(|err| self.resolve_deferred(err))
    }

    fn resolve_deferred(&self, err: DeferredFetchError) -> lyra_core::Error {
        match err {
            DeferredFetchError::Failed(err) => err,
            DeferredFetchError::Refused(auth) => self.refused_session_error(&auth),
        }
    }

    fn fetch_bytes_deferred(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<u8>, DeferredFetchError> {
        let mut auth = self
            .auth_headers(false)
            .map_err(DeferredFetchError::Failed)?;
        let mut fetched = self
            .fetch_with(&auth, url, query)
            .map_err(DeferredFetchError::Failed)?;
        if fetched.status == 401 {
            match self
                .after_refusal(&auth)
                .map_err(DeferredFetchError::Failed)?
            {
                Some(renewed) => {
                    auth = renewed;
                    fetched = self
                        .fetch_with(&auth, url, query)
                        .map_err(DeferredFetchError::Failed)?;
                }
                None => return Err(DeferredFetchError::Refused(auth)),
            }
        }
        if fetched.status == 401 {
            return Err(DeferredFetchError::Refused(auth));
        }
        if let Some(err) = map_http_status(fetched.status, fetched.retry_after) {
            return Err(DeferredFetchError::Failed(err));
        }
        Ok(fetched.body)
    }

    fn fetch_with(
        &self,
        auth: &AuthHeaders,
        url: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<HttpText> {
        let mut headers = [
            ("Authorization", auth.authorization.as_ref()),
            ("Origin", "https://music.apple.com"),
            ("Referer", "https://music.apple.com/"),
            ("User-Agent", USER_AGENT),
            ("Accept", "application/json"),
            (
                "Media-User-Token",
                auth.media_user_token.as_deref().unwrap_or(""),
            ),
        ];
        let header_slice = if auth.media_user_token.is_some() {
            &mut headers[..6]
        } else {
            &headers[..5]
        };
        get_limited(
            &self.inner.agent,
            url,
            header_slice,
            query,
            JSON_BODY_LIMIT,
            |candidate| self.url_allowed(candidate),
            true,
        )
    }

    fn fetch_typed<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<T> {
        let body = self.fetch_bytes(url, query)?;
        serde_json::from_slice(&body)
            .map_err(|_| lyra_core::Error::Other("invalid JSON response".into()))
    }

    fn fetch_typed_deferred<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<T, DeferredFetchError> {
        let body = self.fetch_bytes_deferred(url, query)?;
        serde_json::from_slice(&body).map_err(|_| {
            DeferredFetchError::Failed(lyra_core::Error::Other("invalid JSON response".into()))
        })
    }

    pub(crate) fn get_api_typed<T: DeserializeOwned>(
        &self,
        url_or_path: &str,
    ) -> lyra_core::Result<T> {
        self.fetch_typed(&self.absolute_url(url_or_path), &[])
    }

    pub(crate) fn get_query_typed<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<T> {
        self.fetch_typed(&self.absolute_url(path), query)
    }

    pub(crate) fn get_catalog_typed<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<T> {
        let tag = self.locale_tag()?;
        let pairs = locale::catalog_pairs(&tag, query);
        self.get_query_typed(path, &pairs)
    }

    fn get_catalog_typed_deferred<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, DeferredFetchError> {
        let tag = self.locale_tag().map_err(DeferredFetchError::Failed)?;
        let pairs = locale::catalog_pairs(&tag, query);
        self.fetch_typed_deferred(&self.absolute_url(path), &pairs)
    }

    fn get_api(&self, url_or_path: &str) -> lyra_core::Result<serde_json::Value> {
        self.get_api_typed(url_or_path)
    }

    fn get_catalog(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<serde_json::Value> {
        self.get_catalog_typed(path, query)
    }

    /// Authenticated account-mutation helper shared by favorites, library adds, playlist
    /// writes, and station next-tracks. Any 2xx (including empty 202/204 bodies) succeeds.
    ///
    /// Only pre-send resolve/connect timeouts may be retried; an ambiguous response is never
    /// replayed, and a 401 is replayed once only after confirming Apple refused the request
    /// before applying it.
    pub(crate) fn send_api(
        &self,
        method: ureq::http::Method,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> lyra_core::Result<Vec<u8>> {
        self.send_api_checked(method, url, body)
            .map_err(SendFailure::into_error)
    }

    /// Like [`Self::send_api`], preserving whether a failure was definitive or may have applied.
    pub(crate) fn send_api_checked(
        &self,
        method: ureq::http::Method,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> std::result::Result<Vec<u8>, SendFailure> {
        let target = self.absolute_url(url);
        if !self.url_allowed(&target) {
            return Err(SendFailure::Definitive(lyra_core::Error::Other(
                "refused request url".into(),
            )));
        }
        let mut auth = self.auth_headers(true).map_err(SendFailure::Definitive)?;
        let mut answer = self.send_with(&method, &auth, &target, body, true)?;
        if answer.status == 401
            && let Some(renewed) = self.after_refusal(&auth).map_err(SendFailure::Definitive)?
        {
            auth = renewed;
            answer = self.send_with(&method, &auth, &target, body, true)?;
        }
        let SendAnswer {
            status,
            retry_after,
            body,
        } = answer;
        if let Err(err) = self.check_status(&auth, status, retry_after) {
            // A gateway timeout can arrive after the origin applied the mutation. Keep the
            // write ambiguous so callers reconcile instead of replaying it.
            return Err(if status == 504 {
                SendFailure::Ambiguous(err)
            } else {
                SendFailure::Definitive(err)
            });
        }
        match body {
            Ok(bytes) => Ok(bytes),
            Err(err) => Err(SendFailure::Ambiguous(err)),
        }
    }

    /// Sends one guarded full-list playlist replacement PUT exactly once, after checking
    /// `guard` immediately before the request leaves the process.
    ///
    /// Apple's library API documents no conditional write for this route, so the guard can
    /// narrow but not close the race with another device's edit. A rewrite must never be
    /// replayed: a replay after a 401 token refusal or an ambiguous outcome could overwrite a
    /// concurrent change. Even pre-send retries are disabled so the single attempt stays
    /// directly after the guard.
    pub(crate) fn put_api_guarded(
        &self,
        url: &str,
        body: &serde_json::Value,
        guard: &dyn Fn() -> lyra_core::Result<()>,
    ) -> lyra_core::Result<Vec<u8>> {
        let target = self.absolute_url(url);
        if !self.url_allowed(&target) {
            return Err(lyra_core::Error::Other("refused request url".into()));
        }
        let auth = self.auth_headers(true)?;
        guard()?;
        let SendAnswer {
            status,
            retry_after,
            body: answer_body,
        } = self
            .send_with(&ureq::http::Method::PUT, &auth, &target, Some(body), false)
            .map_err(SendFailure::into_error)?;
        self.check_status(&auth, status, retry_after)?;
        answer_body
    }

    /// Authenticated POST helper preserving the original API for existing callers.
    pub(crate) fn post_api(
        &self,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> lyra_core::Result<Vec<u8>> {
        self.send_api(ureq::http::Method::POST, url, body)
    }

    /// Authenticated POST helper preserving whether a failure was definitive or may have applied.
    pub(crate) fn post_api_checked(
        &self,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> std::result::Result<Vec<u8>, SendFailure> {
        self.send_api_checked(ureq::http::Method::POST, url, body)
    }

    /// The status, `Retry-After` and body (or its read error).
    fn send_with(
        &self,
        method: &ureq::http::Method,
        auth: &AuthHeaders,
        target: &str,
        body: Option<&serde_json::Value>,
        retry_presend: bool,
    ) -> std::result::Result<SendAnswer, SendFailure> {
        let mut_token = auth.media_user_token.as_deref().unwrap_or("");
        macro_rules! with_headers {
            ($request:expr) => {
                $request
                    .header("Authorization", auth.authorization.as_ref())
                    .header("Media-User-Token", mut_token)
                    .header("Origin", "https://music.apple.com")
                    .header("Referer", "https://music.apple.com/")
                    .header("User-Agent", USER_AGENT)
                    .header("Accept", "application/json")
            };
        }
        let mut attempt = 1u32;
        let mut response = loop {
            let result = match method.as_str() {
                "POST" => {
                    let req = with_headers!(self.inner.agent.post(target));
                    match body {
                        Some(json) => req.send_json(json),
                        None => req.send_empty(),
                    }
                }
                "PUT" => {
                    let req = with_headers!(self.inner.agent.put(target));
                    match body {
                        Some(json) => req.send_json(json),
                        None => req.send_empty(),
                    }
                }
                "DELETE" if body.is_none() => with_headers!(self.inner.agent.delete(target)).call(),
                "DELETE" => {
                    return Err(SendFailure::Definitive(lyra_core::Error::Other(
                        "DELETE requests do not accept a body".into(),
                    )));
                }
                _ => {
                    return Err(SendFailure::Definitive(lyra_core::Error::Other(
                        "unsupported account request method".into(),
                    )));
                }
            };
            match result {
                Ok(resp) => break resp,
                Err(err)
                    if retry_presend
                        && !retries_blocked()
                        && is_presend_timeout(&err)
                        && attempt < MAX_ATTEMPTS =>
                {
                    std::thread::sleep(retry_delay(attempt, 0, None));
                    attempt += 1;
                }
                Err(err) if is_ambiguous_send_error(&err) => {
                    return Err(SendFailure::Ambiguous(map_ureq(err)));
                }
                Err(err) => return Err(SendFailure::Definitive(map_ureq(err))),
            }
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
        let body = if (200..=299).contains(&status) {
            response
                .body_mut()
                .with_config()
                .limit(JSON_BODY_LIMIT)
                .read_to_vec()
                .map_err(map_ureq)
        } else {
            Ok(Vec::new())
        };
        Ok(SendAnswer {
            status,
            retry_after,
            body,
        })
    }

    /// Streams typed pages directly through `on_item`, freeing each page before fetching the next.
    fn paged_typed<T: DeserializeOwned>(
        &self,
        first_url: &str,
        max_pages: usize,
        on_item: impl FnMut(T),
    ) -> lyra_core::Result<()> {
        self.paged_typed_query(first_url, &[], max_pages, on_item)
    }

    /// Streams typed pages while preserving non-`offset` query parameters from the initial
    /// request that Apple's `next` link omitted (e.g. `limit`, `include[...]`, `fields[...]`,
    /// `sort`).
    fn paged_typed_query<T: DeserializeOwned>(
        &self,
        first_url: &str,
        carry_query: &[(&str, &str)],
        max_pages: usize,
        mut on_item: impl FnMut(T),
    ) -> lyra_core::Result<()> {
        self.each_page_typed(first_url, carry_query, max_pages, |page| {
            page.into_iter().for_each(&mut on_item);
            true
        })
    }

    /// [`Self::paged_typed_query`] by the page. Stops when `on_page` returns `false`.
    fn each_page_typed<T: DeserializeOwned>(
        &self,
        first_url: &str,
        carry_query: &[(&str, &str)],
        max_pages: usize,
        mut on_page: impl FnMut(Vec<T>) -> bool,
    ) -> lyra_core::Result<()> {
        let mut next = Some(self.absolute_url(first_url));
        let mut seen = HashSet::new();
        for _ in 0..max_pages {
            let Some(candidate) = next.take() else {
                return Ok(());
            };
            let Some(url) = accept_page_url_with(
                &candidate,
                &mut seen,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
            )?
            else {
                return Ok(());
            };
            let extra = missing_page_query(&url, carry_query);
            let page: ApiPage<T> = self.fetch_typed(&url, &extra)?;
            next = page.next;
            if !on_page(page.data) {
                return Ok(());
            }
        }
        // Callers that ask for fewer pages mean to stop early.
        if next.is_some() && max_pages >= MAX_PAGES {
            log::warn!("stopped pagination after {max_pages} pages");
        }
        Ok(())
    }

    fn collect_typed<T: DeserializeOwned, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        f: impl FnMut(T) -> Option<U>,
    ) -> lyra_core::Result<Vec<U>> {
        let mut out = Vec::new();
        self.collect_typed_paged(path, query, f, &mut |page| {
            out.extend(page);
            true
        })?;
        Ok(out)
    }

    /// Typed pages fetched with bounded ordered parallel offset batches where the endpoint's
    /// cursors are unambiguous. Callers that need a complete list collect every page before
    /// returning it, so the UI never renders a partial list.
    fn collect_typed_streaming<T, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        max_pages: usize,
        map: impl FnMut(T) -> Option<U>,
        on_page: &mut dyn FnMut(Vec<U>) -> bool,
    ) -> lyra_core::Result<()>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let first: ApiPage<T> = self.get_query_typed(path, query)?;
        let start_offset = query
            .iter()
            .find(|(key, _)| *key == "offset")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let limit_hint = query
            .iter()
            .find(|(key, _)| *key == "limit")
            .and_then(|(_, value)| value.parse::<usize>().ok());
        let first_url = format!("{path}?offset={start_offset}");
        let client = self.clone();
        let query: Vec<(String, String)> = query
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        let fetch = move |url: &str| -> Result<paging::Page<T>, DeferredFetchError> {
            let pairs: Vec<(&str, &str)> = query
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            let extra = missing_page_query(url, &pairs);
            let page: ApiPage<T> = client.fetch_typed_deferred(url, &extra)?;
            Ok(paging::Page {
                items: page.data,
                next: page.next,
            })
        };
        paging::stream_pages(
            paging::PageStart::Fetched {
                page: paging::Page {
                    items: first.data,
                    next: first.next,
                },
                url: first_url,
                offset: Some(start_offset),
            },
            limit_hint,
            max_pages,
            fetch,
            map,
            |url| self.absolute_url(url),
            |url| self.url_allowed(url),
            on_page,
        )
        .map_err(|err| self.resolve_deferred(err))
    }

    /// Collects every page before returning so callers only ever see a complete list.
    fn collect_typed_complete<T, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        max_pages: usize,
        map: impl FnMut(T) -> Option<U>,
    ) -> lyra_core::Result<Vec<U>>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let mut out = Vec::new();
        self.collect_typed_streaming(path, query, max_pages, map, &mut |page| {
            out.extend(page);
            true
        })?;
        Ok(out)
    }

    /// Library songs from `offset`, by the page. Stops when `on_page` returns `false`.
    fn library_songs_from(
        &self,
        offset: usize,
        on_page: &mut dyn FnMut(Vec<Track>) -> bool,
    ) -> lyra_core::Result<()> {
        self.require_user()?;
        let offset = offset.to_string();
        let limit = ("limit", "100");
        let from = ("offset", offset.as_str());
        let with_albums = ("include[library-songs]", "catalog,albums");
        // `LibrarySongs.Attributes` omits `dateAdded` on Apple's API, whereas the song's
        // parent `library-albums` relationship carries `dateAdded` and Apple Music Web's
        // `sort=-dateAdded` orders the listing newest-added first. Scoped `include[library-songs]`
        // avoids expanding catalog albums for every row. Fall back on HTTP 400 so an API
        // restriction on `sort`/`fields` never blocks loading the Songs tab.
        let queries: [&[(&str, &str)]; 3] = [
            &[
                limit,
                from,
                with_albums,
                ("fields[library-albums]", "dateAdded"),
                ("sort", "-dateAdded"),
            ],
            &[limit, from, with_albums],
            &[limit, from, ("include", "catalog")],
        ];
        let mut delivered = false;
        for (i, query) in queries.iter().enumerate() {
            let result = self.collect_typed_streaming(
                "/v1/me/library/songs",
                query,
                MAX_PAGES,
                map::into_track,
                &mut |page| {
                    delivered = true;
                    on_page(page)
                },
            );
            match result {
                // Starting over after a page has gone out would repeat its songs.
                Err(lyra_core::Error::Network(msg))
                    if msg == "HTTP 400" && !delivered && i + 1 < queries.len() =>
                {
                    log::warn!(
                        "library songs query {} unavailable ({msg}), falling back",
                        i + 1
                    );
                }
                other => return other,
            }
        }
        Ok(())
    }

    /// [`Self::collect_typed`] by the page. Passes `(mapped_items, raw_row_count)` to `on_page`.
    /// Stops when `on_page` returns `false`.
    fn collect_typed_paged<T: DeserializeOwned, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        mut f: impl FnMut(T) -> Option<U>,
        on_page: &mut dyn FnMut(Vec<U>) -> bool,
    ) -> lyra_core::Result<()> {
        let page: ApiPage<T> = self.get_query_typed(path, query)?;
        let mut deliver = |data: Vec<T>| on_page(data.into_iter().filter_map(&mut f).collect());
        if deliver(page.data)
            && let Some(next) = page.next
        {
            self.each_page_typed(&next, query, MAX_PAGES, deliver)?;
        }
        Ok(())
    }

    fn collect_catalog_typed_max<T: DeserializeOwned, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        max_pages: usize,
        mut f: impl FnMut(T) -> Option<U>,
    ) -> lyra_core::Result<Vec<U>> {
        let page: ApiPage<T> = self.get_catalog_typed(path, query)?;
        let mut out = Vec::with_capacity(page.data.len());
        for item in page.data {
            if let Some(mapped) = f(item) {
                out.push(mapped);
            }
        }
        if max_pages > 1
            && let Some(next) = page.next
        {
            match self.paged_typed(&next, max_pages - 1, |item| {
                if let Some(mapped) = f(item) {
                    out.push(mapped);
                }
            }) {
                Ok(()) => {}
                Err(lyra_core::Error::SessionExpired) => {
                    return Err(lyra_core::Error::SessionExpired);
                }
                Err(err) => log::warn!("pagination stopped early for {path}: {err}"),
            }
        }
        Ok(out)
    }

    fn recommendation_first_page(
        &self,
    ) -> lyra_core::Result<(paging::Page<serde_json::Value>, Option<usize>)> {
        let path = "/v1/me/recommendations";
        match self.get_catalog(path, HOME_REC_QUERY) {
            Ok(value) => {
                let page = value_page_from(value);
                if !page.items.is_empty() {
                    return Ok((page, None));
                }
            }
            Err(lyra_core::Error::SessionExpired) => {
                return Err(lyra_core::Error::SessionExpired);
            }
            Err(err) => {
                log::warn!("listen-now recommendations unavailable, falling back: {err}");
            }
        }
        let value = self.get_catalog(path, &[("limit", "10")])?;
        Ok((value_page_from(value), Some(10)))
    }

    fn recommendation_later_pages(
        &self,
        next: String,
        previous_len: usize,
        limit_hint: Option<usize>,
    ) -> lyra_core::Result<Vec<serde_json::Value>> {
        let client = self.clone();
        let fetch =
            move |url: &str| -> Result<paging::Page<serde_json::Value>, DeferredFetchError> {
                let value: serde_json::Value = client.fetch_typed_deferred(url, &[])?;
                Ok(value_page_from(value))
            };
        let mut more = Vec::new();
        let result = paging::stream_pages(
            paging::PageStart::After {
                previous_len,
                url: "/v1/me/recommendations?offset=0".into(),
                offset: Some(0),
                next,
            },
            limit_hint,
            MAX_HOME_REC_PAGES.saturating_sub(1),
            fetch,
            Some,
            |url| self.absolute_url(url),
            |url| self.url_allowed(url),
            &mut |page| {
                more.extend(page);
                true
            },
        );
        match result {
            Ok(()) => Ok(more),
            Err(err) => {
                let err = self.resolve_deferred(err);
                match err {
                    lyra_core::Error::SessionExpired => Err(lyra_core::Error::SessionExpired),
                    err => {
                        log::warn!("pagination stopped early for /v1/me/recommendations: {err}");
                        Ok(more)
                    }
                }
            }
        }
    }

    fn charts_home(&self) -> lyra_core::Result<Vec<Shelf>> {
        let sf = self.storefront()?;
        let env: RawChartsEnvelope = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/charts"),
            &[
                ("types", "albums,playlists,songs"),
                ("limit", "20"),
                ("include[songs]", "albums,artists,library"),
            ],
        )?;
        Ok(map::into_charts(env))
    }

    /// Loads, deduplicates, expands, and maps `/v1/me/recommendations`, caching mapped
    /// `Arc<[Shelf]>` and `Arc<[Playlist]>` directly so cache hits never re-deserialize
    /// `serde_json::Value` trees.
    fn load_recommendations(&self) -> lyra_core::Result<MappedRecommendations> {
        let epoch = lock(&self.inner.cache).recommendations_epoch;
        let sf = self.storefront()?;
        let tag = self.locale_tag()?;
        if let Some(cached) = self.cached_recommendations(&sf, &tag) {
            return Ok(cached);
        }
        let (first, limit_hint) = self.recommendation_first_page()?;
        let first_len = first.items.len();
        let outer_next = first.next.filter(|next| !next.is_empty());
        let mut recs = first.items;
        if let Some(next) = outer_next {
            recs.extend(self.recommendation_later_pages(next, first_len, limit_hint)?);
        }
        map::dedupe_recommendations(&mut recs);
        self.expand_recommendations_parallel(&mut recs)?;
        let non_empty = !recs.is_empty();
        let mapped = MappedRecommendations {
            shelves: map::map_recommendation_list(&recs).into(),
            top_picks_id: map::top_picks_recommendation_id(&recs).map(Arc::from),
            made_for_you: library_artists::recommendation_made_for_you_playlists(&recs).into(),
        };
        drop(recs);
        if non_empty {
            self.cache_recommendations(epoch, &sf, &tag, mapped.clone());
        }
        Ok(mapped)
    }

    fn expand_recommendations_parallel(
        &self,
        recs: &mut [serde_json::Value],
    ) -> lyra_core::Result<()> {
        let budget = AtomicUsize::new(MAX_REC_EXPAND_REQUESTS);
        let expired = AtomicBool::new(false);
        let fetch = |url: &str| self.get_api(url);
        let work_items: Vec<(usize, serde_json::Value)> = recs
            .iter_mut()
            .enumerate()
            .filter(|(_, rec)| recommendation_needs_expand(rec))
            .map(|(idx, rec)| (idx, rec.take()))
            .collect();
        if work_items.is_empty() {
            return Ok(());
        }
        if work_items.len() == 1 {
            let (idx, mut rec) = work_items.into_iter().next().unwrap();
            let res = expand_recommendation_inner(
                &mut rec,
                0,
                MAX_REC_CONTENTS_PAGES,
                &budget,
                &expired,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
                &fetch,
            );
            recs[idx] = rec;
            return res;
        }
        let workers = work_items.len().min(MAX_REC_EXPAND_WORKERS);
        let queue = Mutex::new(work_items.into_iter());
        let done: Mutex<Vec<(usize, serde_json::Value)>> =
            Mutex::new(Vec::with_capacity(recs.len()));

        std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    spawn_inheriting(s, || {
                        while let Some((idx, mut rec)) = lock(&queue).next() {
                            if !expired.load(Ordering::Relaxed)
                                && budget.load(Ordering::Relaxed) > 0
                                && matches!(
                                    expand_recommendation_inner(
                                        &mut rec,
                                        0,
                                        MAX_REC_CONTENTS_PAGES,
                                        &budget,
                                        &expired,
                                        |u| self.absolute_url(u),
                                        |u| self.url_allowed(u),
                                        &fetch,
                                    ),
                                    Err(lyra_core::Error::SessionExpired)
                                )
                            {
                                expired.store(true, Ordering::Relaxed);
                            }
                            lock(&done).push((idx, rec));
                        }
                    })
                })
                .collect();
            for handle in handles {
                let _ = handle.join();
            }
        });

        for (idx, rec) in done
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            recs[idx] = rec;
        }
        if expired.load(Ordering::Relaxed) {
            return Err(lyra_core::Error::SessionExpired);
        }
        Ok(())
    }

    fn personal_home(&self) -> lyra_core::Result<Vec<Shelf>> {
        let (recs, recent) = std::thread::scope(|scope| {
            let recent = spawn_inheriting(scope, || self.optional_recent_played_shelf());
            let recs = self.load_recommendations();
            (recs, recent.join().unwrap_or(Ok(None)))
        });
        let mut rec_err = None;
        let (mut shelves, top_picks_id) = match recs {
            Ok(mapped) => (mapped.shelves.to_vec(), mapped.top_picks_id),
            Err(lyra_core::Error::SessionExpired) => return Err(lyra_core::Error::SessionExpired),
            Err(err) => {
                log::warn!("home recommendations unavailable: {err}");
                rec_err = Some(err);
                (Vec::new(), None)
            }
        };

        merge_home_shelves_with_top_picks(&mut shelves, recent?, top_picks_id.as_deref());
        if log::log_enabled!(log::Level::Debug) {
            let titles: Vec<&str> = shelves.iter().map(|s| s.title.as_str()).collect();
            log::debug!("home shelves ({}): {:?}", shelves.len(), titles);
        }
        if shelves.is_empty() {
            if let Some(err) = rec_err {
                return Err(err);
            }
            return self.charts_home();
        }
        Ok(shelves)
    }

    fn optional_recent_played_shelf(&self) -> lyra_core::Result<Option<Shelf>> {
        match self.collect_catalog_typed_max(
            RECENTLY_PLAYED_PATH,
            &[("types", RECENTLY_PLAYED_TYPES), ("limit", "10")],
            MAX_RECENTLY_PLAYED_PAGES,
            map::into_item,
        ) {
            Ok(mut items) => {
                map::dedupe_items(&mut items);
                Ok((!items.is_empty()).then(|| Shelf {
                    id: map::RECENTLY_PLAYED.into(),
                    title: "Recently Played".into(),
                    items,
                }))
            }
            Err(lyra_core::Error::SessionExpired) => Err(lyra_core::Error::SessionExpired),
            Err(err) => {
                log::warn!("home shelf Recently Played unavailable: {err}");
                Ok(None)
            }
        }
    }

    /// Fetches (or reuses cached) "More by {Artist}" albums and artist `top-songs` in a single
    /// request so album popular-track detection adds zero extra round trips.
    fn artist_context(
        &self,
        sf: &str,
        artist_id: &str,
        album_id: &str,
    ) -> lyra_core::Result<(Vec<Album>, Arc<[Track]>)> {
        let filter_slice = |albums: &[Album]| -> Vec<Album> {
            albums
                .iter()
                .filter(|a| a.id != album_id && !a.title.is_empty())
                .take(24)
                .cloned()
                .collect()
        };
        let generation = lock(&self.inner.cache).generation;
        if let Some(cached) = self.cached_artist_context(sf, artist_id) {
            return Ok((filter_slice(&cached.albums), Arc::clone(&cached.top_songs)));
        }
        let Ok(id) = path_id(artist_id) else {
            return Ok((Vec::new(), Arc::from([])));
        };
        let page = self.get_query_typed::<ApiPage<RawResource>>(
            &format!("/v1/catalog/{sf}/artists/{id}"),
            &[
                ("include", "albums"),
                ("limit[albums]", "25"),
                ("views", "full-albums,top-songs"),
            ],
        )?;
        let Some((albums, top_songs)) = page
            .data
            .into_iter()
            .next()
            .and_then(map::into_artist_albums_and_top_songs)
        else {
            return Ok((Vec::new(), Arc::from([])));
        };
        let top_songs: Arc<[Track]> = top_songs.into();
        if !albums.is_empty() || !top_songs.is_empty() {
            let more_by = filter_slice(&albums);
            let ctx = Arc::new(ArtistContext {
                albums: albums.into(),
                top_songs: Arc::clone(&top_songs),
            });
            self.cache_artist_context(generation, sf, artist_id, ctx);
            return Ok((more_by, top_songs));
        }
        let more_by = albums
            .into_iter()
            .filter(|a| a.id != album_id && !a.title.is_empty())
            .take(24)
            .collect();
        Ok((more_by, top_songs))
    }

    fn extend_tracks(&self, next: Option<&str>, tracks: &mut Vec<Track>) -> lyra_core::Result<()> {
        let Some(next) = next.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        self.paged_typed(next, MAX_PAGES, |res: RawResource| {
            if let Some(track) = map::into_track(res) {
                tracks.push(track);
            }
        })
    }

    /// Fetches every remaining playlist track page with bounded ordered parallel offset batches
    /// and only appends the complete result to `tracks`.
    fn extend_playlist_tracks(
        &self,
        first_url: &str,
        first_page_len: usize,
        next: Option<&str>,
        tracks: &mut Vec<Track>,
    ) -> lyra_core::Result<()> {
        let Some(next) = next.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let client = self.clone();
        let fetch = move |url: &str| -> Result<paging::Page<RawResource>, DeferredFetchError> {
            let page: ApiPage<RawResource> = client.fetch_typed_deferred(url, &[])?;
            Ok(paging::Page {
                items: page.data,
                next: page.next,
            })
        };
        let mut more = Vec::new();
        paging::stream_pages(
            paging::PageStart::After {
                previous_len: first_page_len,
                url: first_url.to_string(),
                offset: Some(0),
                next: next.to_string(),
            },
            None,
            MAX_PAGES,
            fetch,
            map::into_track,
            |url| self.absolute_url(url),
            |url| self.url_allowed(url),
            &mut |page| {
                more.extend(page);
                true
            },
        )
        .map_err(|err| self.resolve_deferred(err))?;
        tracks.extend(more);
        Ok(())
    }

    fn catalog_album(&self, id: &str) -> lyra_core::Result<Album> {
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/albums/{id}"),
            &[
                ("include", ALBUM_INCLUDE),
                ("include[songs]", ALBUM_SONG_INCLUDE),
                ("extend", "editorialNotes"),
                ("views", album_views::VIEWS),
            ],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut album = map::into_album(resource, true).ok_or(lyra_core::Error::NotFound)?;
        let mut top_songs: Arc<[Track]> = Arc::from([]);
        match (tracks_next.as_deref(), album.artist_id.as_deref()) {
            (Some(next), Some(artist_id)) => {
                let album_id = &album.id;
                let (tracks_res, ctx_res) = std::thread::scope(|s| {
                    let ctx_h =
                        spawn_inheriting(s, || self.artist_context(&sf, artist_id, album_id));
                    let mut extra = Vec::new();
                    let tracks_res = self.extend_tracks(Some(next), &mut extra).map(|()| extra);
                    (
                        tracks_res,
                        ctx_h.join().unwrap_or_else(|_| {
                            Err(lyra_core::Error::Other(
                                "artist context worker panicked".into(),
                            ))
                        }),
                    )
                });
                album.tracks.extend(tracks_res?);
                match ctx_res {
                    Ok((more_by, artist_top)) => {
                        album.more_by = more_by;
                        top_songs = artist_top;
                    }
                    Err(err) => log::debug!("artist context unavailable for {album_id}: {err}"),
                }
            }
            (Some(next), None) => self.extend_tracks(Some(next), &mut album.tracks)?,
            (None, Some(artist_id)) => match self.artist_context(&sf, artist_id, &album.id) {
                Ok((more_by, artist_top)) => {
                    album.more_by = more_by;
                    top_songs = artist_top;
                }
                Err(err) => log::debug!("artist context unavailable for {}: {err}", album.id),
            },
            (None, None) => {}
        }
        map::inherit_album(
            &mut album.tracks,
            &album.id,
            &album.title,
            &album.artist,
            album.artist_id.as_deref(),
            album.genre.as_deref(),
            album.release_date.as_deref(),
        );
        map::mark_popular_tracks(&mut album, &top_songs);
        Ok(album)
    }

    fn catalog_album_core_album(&self, sf: &str, id: &str) -> lyra_core::Result<Album> {
        let page: ApiPage<RawResource> = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/albums/{id}"),
            &[
                ("include", ALBUM_INCLUDE),
                ("include[songs]", ALBUM_SONG_INCLUDE),
                ("extend", "editorialNotes"),
            ],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut album = map::into_album(resource, true).ok_or(lyra_core::Error::NotFound)?;
        // A multi-page album must not become Ready (for counts, total duration or playback)
        // until every track page has arrived. Single-page albums still finish in one RTT.
        if let Some(next) = tracks_next.as_deref() {
            self.extend_tracks(Some(next), &mut album.tracks)?;
        }
        map::inherit_album(
            &mut album.tracks,
            &album.id,
            &album.title,
            &album.artist,
            album.artist_id.as_deref(),
            album.genre.as_deref(),
            album.release_date.as_deref(),
        );
        Ok(album)
    }

    fn apply_cached_artist_context(&self, sf: &str, album: &mut Album) {
        if let Some(artist_id) = album.artist_id.as_deref()
            && let Some(cached) = self.cached_artist_context(sf, artist_id)
        {
            album.more_by = cached
                .albums
                .iter()
                .filter(|a| a.id != album.id && !a.title.is_empty())
                .take(24)
                .cloned()
                .collect();
            map::mark_popular_tracks(album, &cached.top_songs);
        }
    }

    fn catalog_album_core(&self, id: &str) -> lyra_core::Result<AlbumCore> {
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let mut album = self.catalog_album_core_album(&sf, &id)?;
        self.apply_cached_artist_context(&sf, &mut album);
        Ok(AlbumCore {
            album,
            extra_tracks_next: None,
            catalog_id: None,
            needs_details: true,
        })
    }

    fn library_album_summary(&self, id: &str) -> lyra_core::Result<AlbumCore> {
        self.require_user()?;
        let encoded = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_query_typed(
            &format!("/v1/me/library/albums/{encoded}"),
            &[("include", "tracks,catalog")],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let catalog_id = resource
            .relationships
            .as_deref()
            .and_then(|r| r.catalog.data.first())
            .and_then(|c| c.id.as_deref())
            .filter(|id| !id.starts_with("l."))
            .map(str::to_string);
        if let Some(catalog_id) = catalog_id {
            match self.storefront().and_then(|sf| {
                self.catalog_album_core_album(&sf, &catalog_id)
                    .map(|album| (sf, album))
            }) {
                Ok((sf, mut album)) => {
                    album.in_library = true;
                    if album.date_added.is_none() {
                        album.date_added = resource
                            .attributes
                            .as_deref()
                            .and_then(|a| a.date_added.clone());
                    }
                    self.apply_cached_artist_context(&sf, &mut album);
                    return Ok(AlbumCore {
                        album,
                        extra_tracks_next: None,
                        catalog_id: Some(catalog_id),
                        needs_details: true,
                    });
                }
                Err(lyra_core::Error::SessionExpired) => {
                    return Err(lyra_core::Error::SessionExpired);
                }
                Err(err) => {
                    log::warn!("library album catalog lookup failed for {catalog_id}: {err}")
                }
            }
        }
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut album = map::into_album(resource, true).ok_or(lyra_core::Error::NotFound)?;
        album.in_library = true;
        self.extend_tracks(tracks_next.as_deref(), &mut album.tracks)?;
        map::inherit_album(
            &mut album.tracks,
            &album.id,
            &album.title,
            &album.artist,
            album.artist_id.as_deref(),
            album.genre.as_deref(),
            album.release_date.as_deref(),
        );
        if let Some(artist_id) = album
            .artist_id
            .as_deref()
            .filter(|id| !id.starts_with("r."))
            && let Ok(sf) = self.storefront()
            && let Some(cached) = self.cached_artist_context(&sf, artist_id)
        {
            map::mark_popular_tracks(&mut album, &cached.top_songs);
        }
        Ok(AlbumCore {
            album,
            extra_tracks_next: None,
            catalog_id: None,
            needs_details: false,
        })
    }

    fn fetch_album_views(&self, sf: &str, id: &str) -> lyra_core::Result<(Vec<Album>, Vec<Album>)> {
        let encoded = path_id(id)?;
        let page = self.get_catalog_typed::<ApiPage<RawResource>>(
            &format!("/v1/catalog/{sf}/albums/{encoded}"),
            &[("views", album_views::VIEWS)],
        )?;
        let Some(views) = page.data.into_iter().next().and_then(|r| r.views) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let mut scratch = Album {
            id: id.to_string(),
            ..Album::default()
        };
        album_views::apply(&mut scratch, *views);
        Ok((scratch.related, scratch.other_versions))
    }

    fn fetch_playlist_first_page(
        &self,
        id: &str,
    ) -> lyra_core::Result<(Playlist, Option<String>, usize, String)> {
        let encoded = path_id(id)?;
        let (path, page): (String, ApiPage<RawResource>) = if id.starts_with("p.") {
            self.require_user()?;
            let path = format!("/v1/me/library/playlists/{encoded}");
            let page =
                self.get_query_typed(&path, &[("include", "tracks,catalog"), PLAYLIST_TAGS])?;
            (path, page)
        } else {
            let sf = self.storefront()?;
            let path = format!("/v1/catalog/{sf}/playlists/{encoded}");
            let page = self.get_catalog_typed(
                &path,
                &[
                    ("include", PLAYLIST_INCLUDE),
                    ("include[songs]", PLAYLIST_SONG_INCLUDE),
                ],
            )?;
            (path, page)
        };
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let first_page_len = resource
            .relationships
            .as_ref()
            .map_or(0, |rels| rels.tracks.data.len());
        let mut playlist =
            map::into_playlist(resource, Vec::new()).ok_or(lyra_core::Error::NotFound)?;
        if id.starts_with("p.") {
            playlist.is_library = true;
        }
        let pid = playlist.id.clone();
        for track in &mut playlist.tracks {
            track.source = Some(lyra_core::PlaySource::Playlist(pid.clone()));
        }
        Ok((playlist, tracks_next, first_page_len, path))
    }

    fn library_album(&self, id: &str) -> lyra_core::Result<Album> {
        self.require_user()?;
        let encoded = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_query_typed(
            &format!("/v1/me/library/albums/{encoded}"),
            &[("include", "tracks,catalog")],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        if let Some(catalog_id) = resource
            .relationships
            .as_deref()
            .and_then(|r| r.catalog.data.first())
            .and_then(|c| c.id.as_deref())
            .filter(|id| !id.starts_with("l."))
        {
            match self.catalog_album(catalog_id) {
                Ok(mut album) => {
                    album.in_library = true;
                    if album.date_added.is_none() {
                        album.date_added = resource.attributes.and_then(|a| a.date_added);
                    }
                    return Ok(album);
                }
                Err(lyra_core::Error::SessionExpired) => {
                    return Err(lyra_core::Error::SessionExpired);
                }
                Err(err) => {
                    log::warn!("library album catalog lookup failed for {catalog_id}: {err}")
                }
            }
        }
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut album = map::into_album(resource, true).ok_or(lyra_core::Error::NotFound)?;
        album.in_library = true;
        self.extend_tracks(tracks_next.as_deref(), &mut album.tracks)?;
        map::inherit_album(
            &mut album.tracks,
            &album.id,
            &album.title,
            &album.artist,
            album.artist_id.as_deref(),
            album.genre.as_deref(),
            album.release_date.as_deref(),
        );
        if let Some(artist_id) = album
            .artist_id
            .as_deref()
            .filter(|id| !id.starts_with("r."))
            && let Ok(sf) = self.storefront()
            && let Some(cached) = self.cached_artist_context(&sf, artist_id)
        {
            map::mark_popular_tracks(&mut album, &cached.top_songs);
        }
        Ok(album)
    }
}

impl Catalog for AppleMusic {
    fn home(&self) -> lyra_core::Result<Vec<Shelf>> {
        if self.is_signed_in() {
            self.personal_home()
        } else {
            self.charts_home()
        }
    }

    fn search(&self, query: &str) -> lyra_core::Result<SearchResults> {
        let sf = self.storefront()?;
        let env: RawSearchEnvelope = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/search"),
            &[
                ("term", query),
                (
                    "types",
                    "songs,albums,artists,playlists,stations,music-videos",
                ),
                ("limit", "25"),
                // As Apple's web player asks. With `topResults`, Apple leaves out most albums,
                // artists and playlists: 3, 1 and 0 of them for "the end of the world".
                ("with", "serverBubbles"),
                ("platform", "web"),
                ("include[songs]", "albums,artists,library"),
                ("include[albums]", "library"),
                ("include[playlists]", "library"),
            ],
        )?;
        Ok(map::into_search(env))
    }

    fn search_cancellable(
        &self,
        query: &str,
        cancel: &CancelToken,
    ) -> lyra_core::Result<SearchResults> {
        let _guard = SearchCancelGuard::set(cancel.clone());
        Catalog::search(self, query)
    }

    fn suggestions(&self, query: &str) -> lyra_core::Result<Vec<String>> {
        Ok(browse::search_suggestions(self, query)?.terms)
    }

    fn suggest(&self, query: &str) -> lyra_core::Result<SearchSuggestions> {
        browse::search_suggestions(self, query)
    }

    fn genres(&self) -> lyra_core::Result<Vec<Genre>> {
        browse::genres(self)
    }
    fn genre(&self, id: &str) -> lyra_core::Result<GenreDetail> {
        browse::genre_detail(self, id)
    }
    fn browse(&self) -> lyra_core::Result<BrowseHome> {
        browse::browse_home(self)
    }

    fn album(&self, id: &str) -> lyra_core::Result<Album> {
        if id.starts_with("l.") {
            self.library_album(id)
        } else {
            self.catalog_album(id)
        }
    }

    fn splits_album_summary(&self) -> bool {
        true
    }

    fn album_summary(&self, id: &str) -> lyra_core::Result<AlbumCore> {
        if id.starts_with("l.") {
            return self.library_album_summary(id);
        }
        self.catalog_album_core(id)
    }

    fn album_details(&self, id: &str, core: &AlbumCore) -> lyra_core::Result<AlbumDetails> {
        if id.starts_with("l.") && core.catalog_id.is_none() {
            return Ok(AlbumDetails::default());
        }
        let album_id = core.catalog_id.as_deref().unwrap_or(core.album.id.as_str());
        let artist_id = core.album.artist_id.as_deref();
        let sf = self.storefront()?;
        let (views_res, ctx_res) = std::thread::scope(|s| {
            let views_h = spawn_inheriting(s, || self.fetch_album_views(&sf, album_id));
            let ctx_h = artist_id
                .map(|aid| spawn_inheriting(s, || self.artist_context(&sf, aid, album_id)));
            let views = views_h.join().unwrap_or_else(|_| {
                Err(lyra_core::Error::Other(
                    "album views worker panicked".into(),
                ))
            });
            let ctx = match ctx_h {
                Some(handle) => handle.join().unwrap_or_else(|_| {
                    Err(lyra_core::Error::Other(
                        "artist context worker panicked".into(),
                    ))
                }),
                None => Ok((Vec::new(), Arc::from([]))),
            };
            (views, ctx)
        });
        let mut incomplete = false;
        let mut retryable_error = None;
        let mut succeeded = false;
        let (related, other_versions) = match views_res {
            Ok(views) => {
                succeeded = true;
                views
            }
            Err(err @ (lyra_core::Error::SessionExpired | lyra_core::Error::Unauthorized)) => {
                return Err(err);
            }
            Err(lyra_core::Error::NotFound) => (Vec::new(), Vec::new()),
            Err(err) => {
                log::debug!("album views unavailable for {album_id}: {err}");
                incomplete = true;
                retryable_error = Some(err);
                (Vec::new(), Vec::new())
            }
        };
        let (more_by, top_songs) = match ctx_res {
            Ok(ctx) => {
                succeeded = true;
                ctx
            }
            Err(err @ (lyra_core::Error::SessionExpired | lyra_core::Error::Unauthorized)) => {
                return Err(err);
            }
            Err(lyra_core::Error::NotFound) => (Vec::new(), Arc::from([])),
            Err(err) => {
                log::debug!("artist context unavailable for {album_id}: {err}");
                incomplete = true;
                if retryable_error.is_none() {
                    retryable_error = Some(err);
                }
                (Vec::new(), Arc::from([]))
            }
        };
        if incomplete && !succeeded {
            return Err(retryable_error.unwrap_or_else(|| {
                lyra_core::Error::Other("album enrichment unavailable".into())
            }));
        }
        Ok(AlbumDetails {
            catalog_album: None,
            extra_tracks: Vec::new(),
            more_by,
            related,
            other_versions,
            top_songs: top_songs.to_vec(),
            incomplete,
        })
    }

    fn playlist(&self, id: &str) -> lyra_core::Result<Playlist> {
        let (mut playlist, tracks_next, first_page_len, tracks_path) =
            self.fetch_playlist_first_page(id)?;
        let initial_len = playlist.tracks.len();
        self.extend_playlist_tracks(
            &format!("{tracks_path}?offset=0"),
            first_page_len,
            tracks_next.as_deref(),
            &mut playlist.tracks,
        )?;
        let pid = playlist.id.clone();
        for track in &mut playlist.tracks[initial_len..] {
            track.source = Some(lyra_core::PlaySource::Playlist(pid.clone()));
        }
        Ok(playlist)
    }

    fn artist(&self, id: &str) -> lyra_core::Result<Artist> {
        if id.starts_with("r.") {
            return self.library_artist(id);
        }
        let generation = lock(&self.inner.cache).generation;
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let signed_in = self.is_signed_in();
        let path = format!("/v1/catalog/{sf}/artists/{id}");
        let (page, public_fallback) = self.artist_page(
            &path,
            vec![
                // `views=full-albums` is a short newest-first slice and, for composers,
                // other people's recordings. The albums relationship is the discography.
                // The other view names are Artists.Views on Get a Catalog Artist.
                // `include[songs]` on the artist endpoint only allows `library` (asking for
                // `albums,artists` here returns HTTP 400); `map::into_artist` inherits
                // `artist_id` onto `top_songs`.
                ("include", "albums"),
                ("include[songs]", "library"),
                ("limit[albums]", "100"),
                ("views", artist_views::VIEWS),
            ],
            signed_in,
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        if let Some(rels) = resource.relationships.as_mut()
            && let Some(next) = rels.albums.next.take()
        {
            let first_items = std::mem::take(&mut rels.albums.data);
            let mut all_albums = Vec::new();
            let client = self.clone();
            let fetch = move |url: &str| -> Result<paging::Page<RawResource>, DeferredFetchError> {
                let page: ApiPage<RawResource> = client.fetch_typed_deferred(url, &[])?;
                Ok(paging::Page {
                    items: page.data,
                    next: page.next,
                })
            };
            paging::stream_pages(
                paging::PageStart::Fetched {
                    page: paging::Page {
                        items: first_items,
                        next: Some(next),
                    },
                    url: format!("{path}?offset=0"),
                    offset: Some(0),
                },
                Some(100),
                MAX_PAGES,
                fetch,
                Some,
                |url| self.absolute_url(url),
                |url| self.url_allowed(url),
                &mut |page| {
                    all_albums.extend(page);
                    true
                },
            )
            .map_err(|err| self.resolve_deferred(err))?;
            rels.albums.data = all_albums;
        }
        let mut artist = map::into_artist(resource).ok_or(lyra_core::Error::NotFound)?;
        reconcile_artist_favorite(&mut artist, signed_in && !public_fallback);
        if !artist.albums.is_empty() || !artist.top_songs.is_empty() {
            let ctx = Arc::new(ArtistContext {
                albums: artist.albums.clone().into(),
                top_songs: artist.top_songs.clone().into(),
            });
            self.cache_artist_context(generation, &sf, &artist.id, ctx);
        }
        Ok(artist)
    }

    fn splits_artist_summary(&self) -> bool {
        true
    }

    fn artist_summary(&self, id: &str) -> lyra_core::Result<Option<Artist>> {
        if id.starts_with("r.") {
            return Ok(None);
        }
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let signed_in = self.is_signed_in();
        let path = format!("/v1/catalog/{sf}/artists/{id}");
        let (page, public_fallback) = self.artist_page(
            &path,
            vec![
                ("include[songs]", "library"),
                ("views", artist_views::SUMMARY_VIEWS),
            ],
            signed_in,
        )?;
        let resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let mut artist = map::into_artist(resource).ok_or(lyra_core::Error::NotFound)?;
        reconcile_artist_favorite(&mut artist, signed_in && !public_fallback);
        artist.partial = true;
        Ok(Some(artist))
    }

    fn artist_top_songs(&self, id: &str) -> lyra_core::Result<Vec<Track>> {
        let raw_id = id.trim();
        if raw_id.is_empty() || raw_id.starts_with("r.") {
            return Ok(Vec::new());
        }
        let sf = self.storefront()?;
        let encoded = path_id(raw_id)?;
        if let Some(cached) = self.cached_artist_top_songs(&sf, &encoded) {
            return Ok(cached.to_vec());
        }
        let tag = self.locale_tag()?;
        let pairs = locale::catalog_pairs(&tag, &[("limit", "30")]);
        let path = format!("/v1/catalog/{sf}/artists/{encoded}/view/top-songs");
        let page: ApiPage<RawResource> = self.get_query_typed(&path, &pairs)?;
        let mut out = Vec::with_capacity(page.data.len().min(ARTIST_TOP_SONGS_TRACK_LIMIT));
        let mut seen = HashSet::with_capacity(page.data.len());
        let push_resource = |res: RawResource, out: &mut Vec<Track>, seen: &mut HashSet<String>| {
            if out.len() >= ARTIST_TOP_SONGS_TRACK_LIMIT {
                return;
            }
            let Some(mut track) = map::into_track(res) else {
                return;
            };
            if track.id.is_empty() || !seen.insert(track.id.clone()) {
                return;
            }
            if track
                .artist_id
                .as_deref()
                .is_none_or(|aid| aid.trim().is_empty())
            {
                track.artist_id = Some(raw_id.to_string());
            }
            track.source = Some(lyra_core::PlaySource::Artist);
            track.popular = true;
            out.push(track);
        };
        for item in page.data {
            push_resource(item, &mut out, &mut seen);
        }
        let mut next = page.next;
        let mut seen_urls = HashSet::new();
        for _ in 1..ARTIST_TOP_SONGS_MAX_PAGES {
            if out.len() >= ARTIST_TOP_SONGS_TRACK_LIMIT {
                break;
            }
            let Some(candidate) = next.take() else {
                break;
            };
            let url = match accept_page_url_with(
                &candidate,
                &mut seen_urls,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
            ) {
                Ok(Some(url)) => url,
                Ok(None) => break,
                Err(err) => {
                    log::warn!("pagination stopped early for {path}: {err}");
                    return Err(err);
                }
            };
            let extra = missing_page_query(&url, &pairs);
            match self.fetch_typed::<ApiPage<RawResource>>(&url, &extra) {
                Ok(more) => {
                    next = more.next;
                    for item in more.data {
                        push_resource(item, &mut out, &mut seen);
                    }
                }
                Err(err) => {
                    log::warn!("pagination stopped early for {path}: {err}");
                    return Err(err);
                }
            }
        }
        let shared: Arc<[Track]> = out.clone().into();
        self.cache_artist_top_songs(&sf, &encoded, shared);
        Ok(out)
    }

    fn motion_cover(&self, target: &MotionTarget) -> lyra_core::Result<Option<MotionCover>> {
        let sf = self.storefront()?;
        let page: ApiPage<RawResource> = match target {
            MotionTarget::Song(song_id) => {
                let id = path_id(song_id)?;
                self.get_catalog_typed::<ApiPage<RawResource>>(
                    &format!("/v1/catalog/{sf}/songs/{id}/albums"),
                    &[("extend", "editorialVideo")],
                )?
            }
            MotionTarget::Artist(id) => {
                if id.is_empty() || id.starts_with("r.") {
                    return Ok(None);
                }
                let id = path_id(id)?;
                self.get_catalog_typed::<ApiPage<RawResource>>(
                    &format!("/v1/catalog/{sf}/artists/{id}"),
                    &[("extend", "editorialVideo")],
                )?
            }
            MotionTarget::Playlist(id) => {
                if id.is_empty() || id.starts_with("p.") {
                    return Ok(None);
                }
                let id = path_id(id)?;
                self.get_catalog_typed::<ApiPage<RawResource>>(
                    &format!("/v1/catalog/{sf}/playlists/{id}"),
                    &[("extend", "editorialVideo")],
                )?
            }
        };
        Ok(motion_of_page(page))
    }

    fn lyrics(&self, track_id: &str) -> lyra_core::Result<Lyrics> {
        if lyra_core::is_library_song_id(track_id) {
            return Err(lyra_core::Error::NotFound);
        }
        let sf = self.storefront()?;
        let id = path_id(track_id)?;
        if let Some(cached) = self.cached_lyrics(&sf, &id) {
            return cached
                .map(|lyrics| (*lyrics).clone())
                .ok_or(lyra_core::Error::NotFound);
        }
        let tag = self.locale_tag()?;
        let script = locale::language_script(&tag);
        let syllable_client = self.clone();
        let line_client = self.clone();
        let syllable_sf = sf.clone();
        let syllable_id = id.clone();
        let line_sf = sf.clone();
        let line_id = id.clone();
        let syllable_tag = tag.clone();
        let syllable_script = script.clone();
        let fetched = fetch_lyrics(
            move || {
                let query = [
                    ("extend", "ttmlLocalizations"),
                    ("l[lyrics]", syllable_tag.as_str()),
                    ("l[script]", syllable_script.as_str()),
                ];
                syllable_client.get_catalog_typed::<ApiPage<RawLyricsItem>>(
                    &format!("/v1/catalog/{syllable_sf}/songs/{syllable_id}/syllable-lyrics"),
                    &query,
                )
            },
            move || {
                let query = [
                    ("extend", "ttmlLocalizations"),
                    ("l[lyrics]", tag.as_str()),
                    ("l[script]", script.as_str()),
                ];
                line_client.get_catalog_typed_deferred::<ApiPage<RawLyricsItem>>(
                    &format!("/v1/catalog/{line_sf}/songs/{line_id}/lyrics"),
                    &query,
                )
            },
            |auth| self.refused_session_error(&auth),
        );
        match &fetched {
            Ok(parsed) => self.cache_lyrics(&sf, &id, Some(Arc::new(parsed.clone()))),
            Err(lyra_core::Error::NotFound) => self.cache_lyrics(&sf, &id, None),
            Err(_) => {}
        }
        fetched
    }

    fn library_playlists(&self) -> lyra_core::Result<Vec<Playlist>> {
        self.require_user()?;
        self.collect_typed_complete(
            "/v1/me/library/playlists",
            &[("limit", "100"), PLAYLIST_TAGS],
            MAX_PAGES,
            |r| map::into_playlist(r, Vec::new()),
        )
    }

    fn library_albums(&self) -> lyra_core::Result<Vec<Album>> {
        self.require_user()?;
        self.collect_typed_complete(
            "/v1/me/library/albums",
            &[("limit", "100"), ("include", "catalog")],
            MAX_PAGES,
            |r| map::into_album(r, true),
        )
    }

    fn library_songs(&self, offset: usize) -> lyra_core::Result<Vec<Track>> {
        let mut out = Vec::new();
        self.library_songs_from(offset, &mut |page| {
            out.extend(page);
            true
        })?;
        Ok(out)
    }

    fn library_songs_paged(
        &self,
        on_page: &mut dyn FnMut(Vec<Track>) -> bool,
    ) -> lyra_core::Result<()> {
        self.library_songs_from(0, on_page)
    }

    fn recently_played(&self) -> lyra_core::Result<Vec<Item>> {
        self.require_user()?;
        let mut items = self.collect_catalog_typed_max(
            RECENTLY_PLAYED_PATH,
            &[("types", RECENTLY_PLAYED_TYPES), ("limit", "10")],
            MAX_RECENTLY_PLAYED_PAGES,
            map::into_item,
        )?;
        map::dedupe_items(&mut items);
        Ok(items)
    }

    fn recently_added(&self) -> lyra_core::Result<Vec<Item>> {
        self.require_user()?;
        self.collect_typed_complete(
            RECENTLY_ADDED_PATH,
            &[("limit", "25"), ("include", "catalog")],
            MAX_PAGES,
            map::into_item,
        )
    }

    fn library_artists(&self) -> lyra_core::Result<Vec<Artist>> {
        self.require_user()?;
        // List rows do not show favourite stars; artist detail hydration fetches the
        // account mark on demand instead of issuing a per-artist catalog request storm.
        self.collect_typed_complete(
            "/v1/me/library/artists",
            &[("limit", "100"), ("include", "catalog")],
            MAX_PAGES,
            library_artists::into_artist,
        )
    }

    fn library_artist(&self, id: &str) -> lyra_core::Result<Artist> {
        self.require_user()?;
        let id = path_id(id)?;
        let (artist_res, albums_res, favorite_res) = std::thread::scope(|s| {
            let albums_path = format!("/v1/me/library/artists/{id}/albums");
            let albums_h = spawn_inheriting(s, move || {
                self.collect_typed(
                    &albums_path,
                    &[("limit", "100"), ("include", "catalog,tracks")],
                    |r| map::into_album(r, true),
                )
            });
            let artist_res = self
                .get_query_typed::<ApiPage<RawResource>>(
                    &format!("/v1/me/library/artists/{id}"),
                    &[("include", "catalog")],
                )
                .and_then(|page| {
                    page.data
                        .into_iter()
                        .next()
                        .and_then(library_artists::into_artist)
                        .ok_or(lyra_core::Error::NotFound)
                });
            // The artist response carries the catalog ID, so account favorite hydration can
            // overlap the slower albums response instead of waiting for it to finish.
            let favorite_h = match &artist_res {
                Ok(artist) if !artist.favorite.is_known() => {
                    library_artist_favorite_catalog_id(artist).map(|catalog_id| {
                        let catalog_id = catalog_id.to_string();
                        spawn_inheriting(s, move || self.library_artist_favorite_state(&catalog_id))
                    })
                }
                _ => None,
            };
            let albums_res = albums_h.join().unwrap_or_else(|_| {
                Err(lyra_core::Error::Other(
                    "library artist worker panicked".into(),
                ))
            });
            let favorite_res = favorite_h.map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(lyra_core::Error::Other(
                        "library artist favorite worker panicked".into(),
                    ))
                })
            });
            (artist_res, albums_res, favorite_res)
        });
        let mut artist = artist_res?;
        artist.albums = albums_res?;
        if let Some(state) = favorite_res.transpose()?.flatten() {
            artist.favorite = state;
        }
        artist.top_songs = artist
            .albums
            .iter()
            .flat_map(|album| album.tracks.iter().cloned())
            .map(|mut t| {
                t.source = Some(lyra_core::PlaySource::Artist);
                t
            })
            .collect();
        Ok(artist)
    }

    fn hydrates_library_artist_favorites(&self) -> bool {
        true
    }

    fn made_for_you(&self) -> lyra_core::Result<Vec<Playlist>> {
        self.require_user()?;
        let _ = self.locale_tag()?;
        let (recs_res, library_res) = std::thread::scope(|s| {
            let library_h = spawn_inheriting(s, || self.library_playlists());
            let recs_res = self.load_recommendations();
            let library_res = library_h.join().unwrap_or_else(|_| {
                Err(lyra_core::Error::Other("playlists worker panicked".into()))
            });
            (recs_res, library_res)
        });
        Ok(library_artists::merge_made_for_you_with_library(
            &recs_res?.made_for_you,
            &library_res?,
        ))
    }

    fn is_personal_mix(&self, playlist: &Playlist) -> bool {
        library_artists::is_personal_playlist(&playlist.title)
    }

    fn made_for_you_with_library(
        &self,
        library_playlists: &[Playlist],
    ) -> lyra_core::Result<Vec<Playlist>> {
        self.require_user()?;
        let _ = self.locale_tag()?;
        let recs = self.load_recommendations()?;
        Ok(library_artists::merge_made_for_you_with_library(
            &recs.made_for_you,
            library_playlists,
        ))
    }

    fn heavy_rotation(&self) -> lyra_core::Result<Vec<Item>> {
        self.require_user()?;
        let page: ApiPage<RawResource> =
            self.get_catalog_typed("/v1/me/history/heavy-rotation", &[("limit", "10")])?;
        let mut items: Vec<Item> = page.data.into_iter().filter_map(map::into_item).collect();
        map::dedupe_items(&mut items);
        Ok(items)
    }

    fn image(&self, url: &str) -> lyra_core::Result<Vec<u8>> {
        if !https_no_userinfo(url) {
            return Err(lyra_core::Error::Other("image url must be https".into()));
        }
        let fetched = get_limited(
            &self.inner.agent,
            url,
            &[("User-Agent", USER_AGENT)],
            &[],
            10 * 1024 * 1024,
            https_no_userinfo,
            false,
        )?;
        if let Some(err) = map_http_status(fetched.status, fetched.retry_after) {
            return Err(err);
        }
        Ok(fetched.body)
    }

    fn song(&self, id: &str) -> lyra_core::Result<Track> {
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_query_typed(
            &format!("/v1/catalog/{sf}/songs/{id}"),
            &[("include", "albums,artists,library")],
        )?;
        page.data
            .into_iter()
            .next()
            .and_then(map::into_track)
            .ok_or(lyra_core::Error::NotFound)
    }

    fn songs(&self, ids: &[&str]) -> lyra_core::Result<Vec<Track>> {
        let (library, catalog): (Vec<&str>, Vec<&str>) =
            ids.iter().partition(|id| lyra_core::is_library_song_id(id));
        let catalog_path = format!("/v1/catalog/{}/songs", self.storefront()?);
        let mut songs = Vec::with_capacity(ids.len());
        for (ids, path, include) in [
            // Albums as well take Apple several seconds for a hundred songs.
            (catalog, catalog_path.as_str(), "library"),
            (library, "/v1/me/library/songs", "catalog"),
        ] {
            for ids in ids.chunks(100) {
                let query = [("ids", &*ids.join(",")), ("include", include)];
                match self.get_query_typed::<ApiPage<RawResource>>(path, &query) {
                    Ok(page) => songs.extend(page.data.into_iter().filter_map(map::into_track)),
                    Err(lyra_core::Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(songs)
    }

    fn radio(&self) -> lyra_core::Result<lyra_core::RadioHome> {
        self.load_radio()
    }
    fn station(&self, id: &str) -> lyra_core::Result<lyra_core::Station> {
        self.load_station(id)
    }
    fn station_for_song(&self, id: &str) -> lyra_core::Result<lyra_core::Station> {
        self.load_song_station(id)
    }
    fn station_for_artist(&self, id: &str) -> lyra_core::Result<lyra_core::Station> {
        self.load_artist_station(id)
    }
    fn autoplay_station(
        &self,
        ids: &[String],
        container: Option<&lyra_core::AutoplayContainer>,
    ) -> lyra_core::Result<String> {
        self.create_continuous_station(ids, container)
    }
    fn autoplay_tracks(
        &self,
        id: &str,
        _offset: usize,
        limit: usize,
    ) -> lyra_core::Result<lyra_core::StationTracks> {
        self.load_station_page(id, limit)
    }
    fn station_tracks(
        &self,
        id: &str,
        offset: usize,
    ) -> lyra_core::Result<lyra_core::StationTracks> {
        self.load_station_tracks(id, offset)
    }
    fn add_to_library(&self, kind: lyra_core::LibraryAdd, id: &str) -> lyra_core::Result<()> {
        self.add_catalog_to_library(kind, id)
    }

    fn song_favorites(&self, ids: &[String]) -> lyra_core::Result<Vec<(String, FavoriteState)>> {
        AppleMusic::song_favorites(self, ids)
    }

    fn supports_song_favorites(&self) -> bool {
        true
    }

    fn set_song_favorite(&self, id: &str, favorite: bool) -> lyra_core::Result<()> {
        AppleMusic::set_song_favorite(self, id, favorite)
    }

    fn suggest_less(&self, id: &str) -> lyra_core::Result<()> {
        AppleMusic::suggest_less(self, id)
    }

    fn set_artist_favorite(&self, id: &str, favorite: bool) -> lyra_core::Result<()> {
        AppleMusic::set_artist_favorite(self, id, favorite)
    }
    fn create_library_playlist(
        &self,
        name: &str,
        description: Option<&str>,
        tracks: &[Track],
    ) -> lyra_core::Result<Playlist> {
        playlists::create_library_playlist(self, name, description, tracks)
    }

    fn create_library_playlist_outcome(
        &self,
        name: &str,
        description: Option<&str>,
        tracks: &[Track],
    ) -> lyra_core::Result<lyra_core::CreatePlaylistOutcome> {
        playlists::create_library_playlist_outcome(self, name, description, tracks)
    }
    fn add_playlist_tracks(&self, id: &str, tracks: &[Track]) -> lyra_core::Result<()> {
        playlists::add_playlist_tracks(self, id, tracks)
    }

    fn link_library_playlist_catalog(&self, id: &str) -> lyra_core::Result<()> {
        playlists::link_library_playlist_catalog(self, id)
    }

    fn playlist_for_update(
        &self,
        id: &str,
    ) -> lyra_core::Result<(Playlist, Vec<lyra_core::PlaylistTrackRef>)> {
        playlists::library_playlist_for_update(self, id)
    }

    fn edit_library_playlist_tracks_guarded(
        &self,
        id: &str,
        expected: &[lyra_core::PlaylistTrackRef],
        desired: &[lyra_core::PlaylistTrackRef],
        guard: &dyn Fn() -> lyra_core::Result<()>,
    ) -> lyra_core::Result<()> {
        playlists::edit_library_playlist_tracks_guarded(self, id, expected, desired, guard)
    }

    fn replace_library_playlist_tracks(
        &self,
        id: &str,
        tracks: &[lyra_core::PlaylistTrackRef],
    ) -> lyra_core::Result<()> {
        playlists::replace_library_playlist_tracks(self, id, tracks)
    }

    fn delete_library_playlist(&self, id: &str) -> lyra_core::Result<()> {
        playlists::delete_library_playlist(self, id)
    }

    fn supports_account_profile(&self) -> bool {
        true
    }

    fn account_profile(&self) -> lyra_core::Result<lyra_core::AccountProfile> {
        profile::account_profile(self)
    }

    fn supports_playlist_folders(&self) -> bool {
        true
    }

    fn library_playlist_folders(&self) -> lyra_core::Result<Vec<lyra_core::PlaylistFolder>> {
        folders::library_playlist_folders(self)
    }

    fn supports_library_pins(&self) -> bool {
        true
    }

    fn library_pins(&self) -> lyra_core::Result<Vec<lyra_core::LibraryPin>> {
        pins::library_pins(self)
    }

    fn set_playlist_pinned(&self, id: &str, pinned: bool) -> lyra_core::Result<()> {
        pins::set_playlist_pinned(self, id, pinned)
    }

    fn move_playlist_pin(&self, id: &str, after: &str) -> lyra_core::Result<()> {
        pins::move_playlist_pin(self, id, after)
    }

    fn set_song_pinned(&self, id: &str, pinned: bool) -> lyra_core::Result<()> {
        pins::set_song_pinned(self, id, pinned)
    }
}

fn parse_lyrics_page(page: ApiPage<RawLyricsItem>) -> lyra_core::Result<Lyrics> {
    let attrs = page
        .data
        .into_iter()
        .next()
        .ok_or(lyra_core::Error::NotFound)?
        .attributes;
    for candidate in [attrs.ttml_localizations, attrs.ttml].into_iter().flatten() {
        let parsed = lyrics::parse_ttml(&candidate);
        if !parsed.lines.is_empty() {
            return Ok(parsed);
        }
    }
    Err(lyra_core::Error::NotFound)
}

/// Fetches syllable and line lyrics in parallel, preferring syllables while retaining the
/// sequential fallback's error rules (rate limits/offline keep the syllable error).
/// `NotFound` means that Apple has neither.
///
/// A successful syllable result returns without waiting for the speculative line request. A
/// deferred 401 from that request only ends the session when the line fallback is needed.
fn fetch_lyrics<S, L, R>(
    get_syllable: S,
    get_line: L,
    refused_session: R,
) -> lyra_core::Result<Lyrics>
where
    S: FnOnce() -> lyra_core::Result<ApiPage<RawLyricsItem>> + Send + 'static,
    L: FnOnce() -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> + Send + 'static,
    R: FnOnce(AuthHeaders) -> lyra_core::Error,
{
    let line = spawn_owned_inheriting(get_line);
    let syllable = spawn_owned_inheriting(get_syllable);
    let syllable = join_lyrics_worker(syllable).and_then(parse_lyrics_page);
    match syllable {
        Ok(lyrics) => Ok(lyrics),
        Err(err) if lyric_failure_blocks_fallback(&err) => Err(err),
        Err(first) => {
            let line = match join_lyrics_worker(line) {
                Ok(page) => parse_lyrics_page(page),
                Err(DeferredFetchError::Failed(err)) => Err(err),
                Err(DeferredFetchError::Refused(auth)) => Err(refused_session(auth)),
            };
            // That there are no line lyrics says nothing about the request that failed.
            match line {
                Ok(lyrics) => Ok(lyrics),
                Err(lyra_core::Error::NotFound) => Err(first),
                Err(other) => Err(other),
            }
        }
    }
}

fn join_lyrics_worker<T>(handle: std::thread::JoinHandle<T>) -> T {
    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

fn lyric_failure_blocks_fallback(err: &lyra_core::Error) -> bool {
    matches!(
        err,
        lyra_core::Error::Network(msg)
            if msg.contains("429") || !text::contains_ignore_ascii_case(msg, "http ")
    )
}

fn parse_ureq_proxy(url: &str, no_proxy: &[String]) -> Option<ureq::Proxy> {
    let base = ureq::Proxy::new(url).ok()?;
    if no_proxy.is_empty() {
        return Some(base);
    }
    let mut builder = ureq::Proxy::builder(base.protocol())
        .host(base.host())
        .port(base.port())
        .resolve_target(base.resolve_target());
    if let Some(user) = base.username() {
        builder = builder.username(user);
        if let Some(pass) = base.password() {
            builder = builder.password(pass);
        }
    } else if let Some(pass) = base.password() {
        builder = builder.username("").password(pass);
    }
    for entry in no_proxy {
        builder = builder.no_proxy(entry);
    }
    builder.build().ok()
}

fn env_proxy() -> Option<ureq::Proxy> {
    match lyra_core::proxy::resolve_env_with(parse_ureq_proxy) {
        lyra_core::proxy::EnvProxyOutcome::Proxy(resolved) => Some(resolved.proxy),
        lyra_core::proxy::EnvProxyOutcome::Invalid { source_var } => {
            log::warn!("ignoring invalid proxy URL in {source_var}");
            None
        }
        lyra_core::proxy::EnvProxyOutcome::None => None,
    }
}

pub(crate) fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(env_proxy())
        .max_idle_connections(32)
        .max_idle_connections_per_host(8)
        .max_idle_age(MAX_IDLE)
        .timeout_resolve(Some(Duration::from_secs(4)))
        .timeout_connect(Some(Duration::from_secs(4)))
        .timeout_send_request(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(12)))
        .timeout_global(Some(Duration::from_secs(25)))
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    ureq::Agent::with_parts(
        config,
        net::connector(),
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

fn is_presend_timeout(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::Timeout(ureq::Timeout::Connect | ureq::Timeout::Resolve)
    )
}

/// Whether a transport error can happen only after the request may have reached Apple.
fn is_ambiguous_send_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(timeout) => {
            !matches!(timeout, ureq::Timeout::Resolve | ureq::Timeout::Connect)
        }
        ureq::Error::Protocol(_)
        | ureq::Error::BodyStalled
        | ureq::Error::BodyExceedsLimit(_)
        | ureq::Error::LargeResponseHeader(_, _) => true,
        ureq::Error::Io(e) => matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::Interrupted
        ),
        _ => false,
    }
}

/// A GET outcome that can defer ending the user's session after a 401.
pub(crate) enum DeferredFetchError {
    Failed(lyra_core::Error),
    Refused(AuthHeaders),
}

impl From<lyra_core::Error> for DeferredFetchError {
    fn from(err: lyra_core::Error) -> Self {
        Self::Failed(err)
    }
}

pub(crate) struct HttpText {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

/// Map an HTTP status. 429 keeps `Retry-After`; response bodies are never included.
pub(crate) fn map_http_status(
    status: u16,
    retry_after: Option<Duration>,
) -> Option<lyra_core::Error> {
    match status {
        200..=299 => None,
        401 | 403 => Some(lyra_core::Error::Unauthorized),
        404 => Some(lyra_core::Error::NotFound),
        409 | 412 => Some(lyra_core::Error::Conflict),
        429 => {
            let wait = retry_after
                .map(|d| format!("; retry after {}s", d.as_secs().max(1)))
                .unwrap_or_default();
            Some(lyra_core::Error::Network(format!("HTTP 429{wait}")))
        }
        code => Some(lyra_core::Error::Network(format!("HTTP {code}"))),
    }
}

pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    parse_retry_after_at(value, unix_secs())
}

pub(crate) fn parse_retry_after_at(value: &str, now: u64) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    Some(Duration::from_secs(http_date(value)?.saturating_sub(now)))
}

pub(crate) fn retry_delay(attempt: u32, status: u16, retry_after: Option<Duration>) -> Duration {
    let wait = if status == 429 {
        retry_after.unwrap_or_else(|| backoff(attempt))
    } else {
        backoff(attempt)
    };
    wait.min(RETRY_CAP)
}

fn backoff(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    let capped = Duration::from_millis(400)
        .saturating_mul(1u32 << shift)
        .min(RETRY_CAP);
    let half = capped / 2;
    (half + jitter(half)).min(RETRY_CAP)
}

fn jitter(span: Duration) -> Duration {
    let nanos = span.as_nanos();
    if nanos == 0 {
        return Duration::ZERO;
    }
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
            | 1;
        let _ = STATE.compare_exchange(0, x, Ordering::Relaxed, Ordering::Relaxed);
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    STATE.store(x | 1, Ordering::Relaxed);
    Duration::from_nanos((x.wrapping_mul(0x2545_F491_4F6C_DD1D) as u128 % nanos) as u64)
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn http_date(value: &str) -> Option<u64> {
    let mut parts = value.split_once(',')?.1.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month_str = parts.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|&m| m == month_str)? as u32
        + 1;
    let year: i32 = parts.next()?.parse().ok()?;
    let clock = parts.next()?;
    if parts.next() != Some("GMT") {
        return None;
    }
    let mut hm = clock.split(':');
    let (hour, min, sec): (u32, u32, u32) = (
        hm.next()?.parse().ok()?,
        hm.next()?.parse().ok()?,
        hm.next()?.parse().ok()?,
    );
    if hour > 23 || min > 59 || sec > 60 || !(1..=31).contains(&day) {
        return None;
    }
    let secs = days_from_civil(year, month, day)? * 86_400
        + i64::from(hour) * 3_600
        + i64::from(min) * 60
        + i64::from(sec);
    u64::try_from(secs).ok()
}

/// Howard Hinnant's civil-from-days, inverted. `None` if the day is not in the month.
fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    const MONTH_LEN: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let len = MONTH_LEN.get(month.checked_sub(1)? as usize).copied()?;
    if day == 0 || day > if month == 2 && leap { 29 } else { len } {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy =
        (153 * (i64::from(month) + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

pub(crate) fn map_ureq(err: ureq::Error) -> lyra_core::Error {
    match err {
        ureq::Error::StatusCode(code) => {
            map_http_status(code, None).unwrap_or(lyra_core::Error::Network(format!("HTTP {code}")))
        }
        ureq::Error::Json(_) => lyra_core::Error::Other("invalid JSON response".into()),
        ureq::Error::BodyExceedsLimit(_) => {
            lyra_core::Error::Other("response exceeds size limit".into())
        }
        other => lyra_core::Error::Network(redact_secrets(&other.to_string())),
    }
}

/// Idempotent GET with redirect allowlist and bounded retry/backoff.
///
/// `catalog` marks idempotent catalog/API reads that may answer slowly on a connection used
/// within [`lyra_core::net`]'s recent window, allowing them to wait longer before a retry on a
/// fresh connection.
pub(crate) fn get_limited(
    agent: &ureq::Agent,
    start_url: &str,
    headers: &[(&str, &str)],
    query: &[(&str, &str)],
    limit: u64,
    allow: impl Fn(&str) -> bool,
    catalog: bool,
) -> lyra_core::Result<HttpText> {
    if retries_blocked() {
        return get_once(agent, start_url, headers, query, limit, &allow, catalog);
    }
    if search_cancelled() {
        return Err(lyra_core::Error::Other("search replaced".into()));
    }
    let mut attempt = 1u32;
    loop {
        match get_once(agent, start_url, headers, query, limit, &allow, catalog) {
            Ok(fetched)
                if (fetched.status == 429 || (500..600).contains(&fetched.status))
                    && attempt < MAX_ATTEMPTS =>
            {
                if sleep_unless_search_cancelled(retry_delay(
                    attempt,
                    fetched.status,
                    fetched.retry_after,
                )) {
                    return Ok(fetched);
                }
                attempt += 1;
            }
            Ok(fetched) => return Ok(fetched),
            Err(err)
                if matches!(&err, lyra_core::Error::Network(m) if !m.contains("HTTP "))
                    && attempt < MAX_ATTEMPTS =>
            {
                if sleep_unless_search_cancelled(retry_delay(attempt, 0, None)) {
                    return Err(err);
                }
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Sleeps out a retry delay, returning true early when the live search was replaced.
fn sleep_unless_search_cancelled(delay: Duration) -> bool {
    if SEARCH_CANCEL.with(|slot| slot.borrow().is_none()) {
        std::thread::sleep(delay);
        return false;
    }
    let deadline = Instant::now() + delay;
    loop {
        if search_cancelled() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}

fn get_once(
    agent: &ureq::Agent,
    start_url: &str,
    headers: &[(&str, &str)],
    query: &[(&str, &str)],
    limit: u64,
    allow: impl Fn(&str) -> bool,
    catalog: bool,
) -> lyra_core::Result<HttpText> {
    if !allow(start_url) {
        return Err(lyra_core::Error::Other("refused request url".into()));
    }
    let mut url = Cow::Borrowed(start_url);
    let mut send_query = true;
    for _ in 0..5 {
        let request = || {
            let mut request = agent.get(url.as_ref());
            for &(key, value) in headers {
                request = request.header(key, value);
            }
            if send_query {
                for &(key, value) in query {
                    request = request.query(key, value);
                }
            }
            request
        };
        let mut response = if retries_blocked() {
            request().call()
        } else if catalog {
            let agent = agent.clone();
            let url_owned = url.to_string();
            let headers: Vec<(String, String)> = headers
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect();
            let query: Vec<(String, String)> = query
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect();
            net::ask_catalog(MAX_IDLE, move || {
                let mut request = agent.get(&url_owned);
                for (key, value) in &headers {
                    request = request.header(key.as_str(), value.as_str());
                }
                if send_query {
                    for (key, value) in &query {
                        request = request.query(key.as_str(), value.as_str());
                    }
                }
                request.call()
            })
        } else {
            net::ask(MAX_IDLE, || request().call())
        }
        .map_err(map_ureq)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let _ = response
                .body_mut()
                .with_config()
                .limit(64 * 1024)
                .read_to_vec();
            let next = resolve_redirect(&url, &location)
                .ok_or_else(|| lyra_core::Error::Other("invalid redirect".into()))?;
            if !allow(&next) {
                return Err(lyra_core::Error::Other("refused redirect".into()));
            }
            url = Cow::Owned(next);
            send_query = false;
            continue;
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(map_ureq)?;
        return Ok(HttpText {
            status,
            retry_after,
            body,
        });
    }
    Err(lyra_core::Error::Other("too many redirects".into()))
}

// ── Recommendation expansion & shelf merge ───────────────────────────────────

fn recommendation_needs_expand(rec: &serde_json::Value) -> bool {
    if relationship_next(rec, "contents").is_some()
        || relationship_next(rec, "recommendations").is_some()
    {
        return true;
    }
    rec.pointer("/relationships/recommendations/data")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|c| c.iter().any(recommendation_needs_expand))
        || rec
            .pointer("/relationships/contents/data")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .filter(|i| map::is_personal_recommendation(i))
                    .any(recommendation_needs_expand)
            })
}

#[allow(clippy::too_many_arguments)]
fn expand_recommendation_inner(
    rec: &mut serde_json::Value,
    depth: u8,
    max_pages: usize,
    budget: &AtomicUsize,
    expired: &AtomicBool,
    to_absolute: impl Fn(&str) -> String + Copy,
    allow: impl Fn(&str) -> bool + Copy,
    fetch: &impl Fn(&str) -> lyra_core::Result<serde_json::Value>,
) -> lyra_core::Result<()> {
    if depth > 4 || expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    for rel in ["contents", "recommendations"] {
        if expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        if let Some(next) = relationship_next(rec, rel) {
            let mut pages_left = max_pages;
            let mut next_opt = Some(to_absolute(&next));
            let mut more = Vec::new();
            let mut seen = HashSet::new();
            while pages_left > 0 {
                let Some(candidate) = next_opt.take() else {
                    break;
                };
                if expired.load(Ordering::Relaxed) {
                    return Err(lyra_core::Error::SessionExpired);
                }
                let Some(url) = accept_page_url_with(&candidate, &mut seen, to_absolute, allow)?
                else {
                    break;
                };
                if budget
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                    .is_err()
                {
                    break;
                }
                pages_left -= 1;
                match fetch(&url) {
                    Ok(mut page) => {
                        next_opt = next_link(&page);
                        more.extend(take_data_array(&mut page));
                    }
                    Err(lyra_core::Error::SessionExpired) => {
                        expired.store(true, Ordering::Relaxed);
                        return Err(lyra_core::Error::SessionExpired);
                    }
                    Err(err) => {
                        log::warn!("recommendation {rel} next unavailable: {err}");
                        break;
                    }
                }
            }
            if !more.is_empty() {
                append_relationship(rec, rel, more);
            }
        }
    }
    if expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    for (pointer, only_recs) in [
        ("/relationships/recommendations/data", false),
        ("/relationships/contents/data", true),
    ] {
        if let Some(nested) = rec
            .pointer_mut(pointer)
            .and_then(serde_json::Value::as_array_mut)
        {
            for child in nested {
                if expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
                    break;
                }
                if only_recs && !map::is_personal_recommendation(child) {
                    continue;
                }
                expand_recommendation_inner(
                    child,
                    depth + 1,
                    max_pages,
                    budget,
                    expired,
                    to_absolute,
                    allow,
                    fetch,
                )?;
            }
        }
    }
    Ok(())
}

fn relationship_next(rec: &serde_json::Value, rel: &str) -> Option<String> {
    rec.get("relationships")?
        .get(rel)?
        .get("next")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn merge_home_shelves_with_top_picks(
    shelves: &mut Vec<Shelf>,
    recent: Option<Shelf>,
    top_picks_id: Option<&str>,
) {
    shelves.retain(|sh| !sh.title.trim().eq_ignore_ascii_case("heavy rotation"));
    let Some(recent_shelf) = recent else { return };
    if let Some(existing) = shelves.iter_mut().find(|sh| {
        sh.id == map::RECENTLY_PLAYED || sh.title.trim().eq_ignore_ascii_case("recently played")
    }) {
        existing.items = recent_shelf.items;
        return;
    }
    let pos = usize::from(shelves.first().is_some_and(|sh| {
        top_picks_id.is_some_and(|id| sh.id == id)
            || text::starts_with_ignore_ascii_case(sh.title.trim(), "top picks")
    }));
    shelves.insert(pos, recent_shelf);
}

#[cfg(test)]
fn paginate(
    first_url: &str,
    fetch: impl FnMut(&str) -> lyra_core::Result<serde_json::Value>,
) -> lyra_core::Result<Vec<serde_json::Value>> {
    paginate_max_with(first_url, MAX_PAGES, absolute_api, api_host_allowed, fetch)
}

#[cfg(test)]
fn paginate_max_with(
    first_url: &str,
    max_pages: usize,
    to_absolute: impl Fn(&str) -> String,
    allow: impl Fn(&str) -> bool,
    mut fetch: impl FnMut(&str) -> lyra_core::Result<serde_json::Value>,
) -> lyra_core::Result<Vec<serde_json::Value>> {
    let mut next = Some(to_absolute(first_url));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..max_pages {
        let Some(candidate) = next.take() else {
            return Ok(out);
        };
        let Some(url) = accept_page_url_with(&candidate, &mut seen, &to_absolute, &allow)? else {
            return Ok(out);
        };
        let mut page = fetch(&url)?;
        next = next_link(&page);
        out.extend(take_data_array(&mut page));
    }
    if next.is_some() && max_pages >= MAX_PAGES {
        log::warn!(
            "stopped pagination after {max_pages} pages; returning {} resources",
            out.len()
        );
    }
    Ok(out)
}

fn accept_page_url_with(
    url: &str,
    seen: &mut HashSet<String>,
    to_absolute: impl Fn(&str) -> String,
    allow: impl Fn(&str) -> bool,
) -> lyra_core::Result<Option<String>> {
    let absolute = to_absolute(url);
    if !allow(&absolute) {
        log::warn!("stopped pagination: next link is not on amp-api");
        return Ok(None);
    }
    let canonical = absolute.split('#').next().unwrap_or(&absolute).to_string();
    if !seen.insert(canonical.clone()) {
        return Err(lyra_core::Error::Other("pagination loop".into()));
    }
    Ok(Some(canonical))
}

/// Returns the non-`offset` query parameters from `query` that are not already present on `url`.
fn missing_page_query<'a>(url: &str, query: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    if query.is_empty() {
        return Vec::new();
    }
    let existing: Vec<Cow<'_, str>> = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split_once('=').map_or(pair, |(k, _)| k))
        .map(percent_decode_key)
        .collect();
    query
        .iter()
        .copied()
        .filter(|(k, _)| *k != "offset" && !existing.iter().any(|have| have.as_ref() == *k))
        .collect()
}

fn percent_decode_key(raw: &str) -> Cow<'_, str> {
    if !raw.contains('%') {
        return Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn next_link(page: &serde_json::Value) -> Option<String> {
    page.get("next")
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn value_page_from(mut value: serde_json::Value) -> paging::Page<serde_json::Value> {
    let next = next_link(&value);
    let items = take_data_array(&mut value);
    paging::Page { items, next }
}

fn take_data_array(page: &mut serde_json::Value) -> Vec<serde_json::Value> {
    let resources = page.get_mut("resources").map(serde_json::Value::take);
    let mut items = match page.get_mut("data").map(serde_json::Value::take) {
        Some(serde_json::Value::Array(items)) => items,
        _ => Vec::new(),
    };
    if let Some(serde_json::Value::Object(map)) = resources.as_ref() {
        for item in &mut items {
            hydrate_resource(item, map, 0);
        }
    }
    items
}

/// Resolves JSON:API `{id, type}` resource stubs from `resources[type][id]` (`format[resources]=map`).
fn hydrate_resource(
    value: &mut serde_json::Value,
    resources: &serde_json::Map<String, serde_json::Value>,
    depth: u8,
) {
    if depth > 5 {
        return;
    }
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if !obj.contains_key("attributes")
        && let (Some(id), Some(kind)) = (
            obj.get("id").and_then(serde_json::Value::as_str),
            obj.get("type").and_then(serde_json::Value::as_str),
        )
        && let Some(full) = resources
            .get(kind)
            .and_then(|bucket| bucket.get(id))
            .and_then(serde_json::Value::as_object)
    {
        for (k, v) in full {
            if !obj.contains_key(k) {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(rels) = obj
        .get_mut("relationships")
        .and_then(serde_json::Value::as_object_mut)
    {
        for rel in rels.values_mut() {
            if let Some(data) = rel
                .get_mut("data")
                .and_then(serde_json::Value::as_array_mut)
            {
                for child in data {
                    hydrate_resource(child, resources, depth + 1);
                }
            }
        }
    }
}

// ── URL validation & secret redaction ────────────────────────────────────────

fn api_host_allowed(url: &str) -> bool {
    https_host(url).is_some_and(|h| h.eq_ignore_ascii_case("amp-api.music.apple.com"))
}

pub(crate) fn browse_host_allowed(url: &str) -> bool {
    https_host(url).is_some_and(|h| h.eq_ignore_ascii_case("music.apple.com"))
}

fn https_no_userinfo(url: &str) -> bool {
    https_host(url).is_some()
}

fn https_host(url: &str) -> Option<&str> {
    let hostport = url
        .trim()
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?;
    if hostport.is_empty() || hostport.contains('@') {
        return None;
    }
    match hostport.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(host)
        }
        None => Some(hostport),
        Some(_) => None,
    }
}

fn resolve_redirect(current: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_string());
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    let origin = current.split(['?', '#']).next()?;
    if location.starts_with('/') {
        let mut parts = origin.splitn(4, '/');
        let (scheme, empty, host) = (parts.next()?, parts.next()?, parts.next()?);
        return empty
            .is_empty()
            .then(|| format!("{scheme}//{host}{location}"));
    }
    let base = origin.rsplit_once('/').map_or(origin, |(dir, _)| dir);
    Some(format!("{base}/{location}"))
}

fn redact_secrets(input: &str) -> String {
    let mut s = redact_jwts(Cow::Borrowed(input));
    for field in ["musicUserToken", "mediaUserToken", "music_user_token"] {
        s = redact_json_string_field(s, field);
    }
    s = redact_header_value(s, "Media-User-Token");
    s = redact_header_value(s, "Authorization");
    redact_cookie(s, "media-user-token").into_owned()
}

fn redact_jwts(input: Cow<'_, str>) -> Cow<'_, str> {
    if !input.contains("eyJ") {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = rest.find("eyJ") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let len = token::jwt_span(tail);
        if len >= 8 {
            out.push_str("<redacted>");
            rest = &tail[len..];
        } else {
            out.push_str("eyJ");
            rest = &tail[3..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn redact_json_string_field<'a>(input: Cow<'a, str>, field: &str) -> Cow<'a, str> {
    if !input.contains(field) {
        return input;
    }
    let needle = format!("\"{field}\"");
    if !input.contains(&needle) {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = rest.find(&needle) {
        out.push_str(&rest[..start + needle.len()]);
        rest = &rest[start + needle.len()..];
        let trimmed = rest.trim_start();
        let skipped = rest.len() - trimmed.len();
        if let Some(value) = trimmed.strip_prefix(':') {
            let after = value.trim_start();
            let colon_skip = value.len() - after.len();
            if let Some(quoted) = after.strip_prefix('"')
                && let Some(end) = quoted.find('"')
            {
                out.push_str(&rest[..skipped]);
                out.push(':');
                out.push_str(&value[..colon_skip]);
                out.push_str("\"<redacted>\"");
                rest = &quoted[end + 1..];
                continue;
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn redact_header_value<'a>(input: Cow<'a, str>, header: &str) -> Cow<'a, str> {
    if !text::contains_ignore_ascii_case(&input, header) {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = text::find_ignore_ascii_case(rest, header) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let after_name = &tail[header.len()..];
        let Some(colon) = after_name.find(':') else {
            out.push_str(&tail[..header.len()]);
            rest = after_name;
            continue;
        };
        let value = after_name[colon + 1..].trim_start();
        out.push_str(&tail[..tail.len() - value.len()]);
        let after_val = if header.eq_ignore_ascii_case("authorization")
            && text::starts_with_ignore_ascii_case(value, "bearer ")
        {
            out.push_str("Bearer <redacted>");
            &value[7..]
        } else {
            out.push_str("<redacted>");
            value
        };
        let end = after_val
            .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .unwrap_or(after_val.len());
        rest = &after_val[end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn redact_cookie<'a>(input: Cow<'a, str>, name: &str) -> Cow<'a, str> {
    if !text::contains_ignore_ascii_case(&input, name) {
        return input;
    }
    let needle = format!("{name}=");
    if !text::contains_ignore_ascii_case(&input, &needle) {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = text::find_ignore_ascii_case(rest, &needle) {
        out.push_str(&rest[..start + needle.len()]);
        let value = &rest[start + needle.len()..];
        out.push_str("<redacted>");
        let end = value
            .find(|c: char| c.is_whitespace() || c == ';')
            .unwrap_or(value.len());
        rest = &value[end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn stored_token_reusable(state: &CredsState, now: u64) -> bool {
    !state.creds.developer_token.is_empty()
        && state
            .developer_token_exp
            .is_none_or(|exp| token::token_fresh(exp, now))
}

fn append_relationship(resource: &mut serde_json::Value, name: &str, more: Vec<serde_json::Value>) {
    let Some(rel) = resource
        .get_mut("relationships")
        .and_then(|rels| rels.get_mut(name))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    if let Some(data) = rel
        .entry("data")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
    {
        data.extend(more);
    }
}

#[cfg(test)]
fn absolute_api(url_or_path: &str) -> String {
    let trimmed = url_or_path.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("{API_BASE}{trimmed}")
    } else {
        format!("{API_BASE}/{trimmed}")
    }
}

fn motion_of_page(page: ApiPage<RawResource>) -> Option<MotionCover> {
    let attrs = page.data.into_iter().next()?.attributes?;
    map::editorial_video_motion(attrs.editorial_video.as_ref())
}

fn path_id(id: &str) -> lyra_core::Result<String> {
    if id.is_empty() {
        Err(lyra_core::Error::NotFound)
    } else {
        Ok(encode_segment(id))
    }
}

/// Catalog artist ID that can carry a library artist's account favourite mark.
fn library_artist_favorite_catalog_id(artist: &Artist) -> Option<&str> {
    artist.catalog_id.as_deref().map(str::trim).filter(|id| {
        !id.is_empty() && !id.starts_with("r.") && !id.starts_with("l.") && !id.starts_with("p.")
    })
}

/// `inFavorites` is only meaningful for a signed-in account request.
fn reconcile_artist_favorite(artist: &mut Artist, signed_in: bool) {
    if !signed_in {
        artist.favorite = FavoriteState::Unknown;
    }
}

pub(crate) fn encode_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (32..127).contains(&b))
}

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read fixture {name}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accept_page_url(url: &str, seen: &mut HashSet<String>) -> lyra_core::Result<Option<String>> {
        accept_page_url_with(url, seen, absolute_api, api_host_allowed)
    }

    fn merge_home_shelves(shelves: &mut Vec<Shelf>, recent: Option<Shelf>) {
        merge_home_shelves_with_top_picks(shelves, recent, None);
    }

    fn expand_recommendation_with(
        rec: &mut serde_json::Value,
        depth: u8,
        max_pages: usize,
        budget: &mut usize,
        fetch: &mut impl FnMut(&str) -> lyra_core::Result<serde_json::Value>,
    ) -> lyra_core::Result<()> {
        let atomic_budget = AtomicUsize::new(*budget);
        let expired = AtomicBool::new(false);
        let fetch = Mutex::new(fetch);
        let res = expand_recommendation_inner(
            rec,
            depth,
            max_pages,
            &atomic_budget,
            &expired,
            absolute_api,
            api_host_allowed,
            &|url| (lock(&fetch))(url),
        );
        *budget = atomic_budget.load(Ordering::Relaxed);
        res
    }

    #[test]
    fn catalog_reads_ask_for_the_library_relationship() {
        assert!(ALBUM_INCLUDE.split(',').any(|part| part == "library"));
        assert!(ALBUM_SONG_INCLUDE.split(',').any(|part| part == "library"));
        assert!(
            !ALBUM_SONG_INCLUDE
                .split(',')
                .any(|part| part == "composers"),
            "composerName is already in song attributes; expanding composers slows album opens"
        );
        assert!(PLAYLIST_INCLUDE.split(',').any(|part| part == "library"));
        assert!(
            PLAYLIST_SONG_INCLUDE
                .split(',')
                .any(|part| part == "library")
        );
        assert!(
            PLAYLIST_SONG_INCLUDE
                .split(',')
                .any(|part| part == "artists")
        );
        assert!(
            !PLAYLIST_SONG_INCLUDE
                .split(',')
                .any(|part| part == "albums"),
            "albums expansion adds multi-second latency per 100 songs; album links resolve on demand"
        );
    }

    #[test]
    fn recently_added_is_the_library_resource_not_play_history() {
        assert_eq!(RECENTLY_ADDED_PATH, "/v1/me/library/recently-added");
        assert_eq!(RECENTLY_PLAYED_PATH, "/v1/me/recent/played");
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            Catalog::recently_added(&signed_out),
            Err(lyra_core::Error::Unauthorized)
        ));
    }

    #[test]
    fn library_song_pages_join_catalog_ids() {
        let first = "https://amp-api.music.apple.com/v1/me/library/songs?limit=100&offset=0";
        let second = "https://amp-api.music.apple.com/v1/me/library/songs?limit=100&offset=100";
        let pages = paginate(first, |url| {
            let (id, next) = if url.contains("offset=100") { ("9002", None) } else { ("9001", Some(second)) };
            Ok(serde_json::json!({
                "data": [{ "id": format!("i.{id}"), "type": "library-songs", "attributes": { "name": id, "artistName": "A", "playParams": { "catalogId": id } } }],
                "next": next,
            }))
        })
        .unwrap();
        let tracks = map::map_collected_tracks(&pages);
        assert_eq!(
            tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["9001", "9002"]
        );
    }

    #[test]
    fn redacts_media_user_tokens_and_bearer_values() {
        let raw = concat!(
            "Media-User-Token: mut-secret\n",
            "Authorization: Bearer bearer-secret\n",
            r#"{"musicUserToken":"json-secret","mediaUserToken":"json2","music_user_token":"json3"}"#,
            "\nCookie: media-user-token=cookie-secret; theme=dark\n",
        );
        let out = redact_secrets(raw);
        for secret in [
            "mut-secret",
            "bearer-secret",
            "json-secret",
            "json2",
            "json3",
            "cookie-secret",
        ] {
            assert!(!out.contains(secret), "{out}");
        }
        assert!(out.contains("<redacted>"));
        assert!(out.contains("theme=dark"));
    }

    #[test]
    fn client_is_clone_send_sync() {
        fn assert_bounds<T: Clone + Send + Sync>() {}
        assert_bounds::<AppleMusic>();
    }

    #[test]
    fn empty_storefront_defaults_without_logging_secrets() {
        let signed_out = AppleMusic::new(Credentials {
            developer_token: "secret-token".into(),
            media_user_token: String::new(),
            storefront: String::new(),
        });
        assert_eq!(signed_out.storefront().unwrap(), "us");
        let client = AppleMusic::new(Credentials {
            developer_token: "secret-token".into(),
            media_user_token: "secret-mut".into(),
            storefront: String::new(),
        });
        let rendered = format!("{client:?}");
        assert!(
            !rendered.contains("secret-token")
                && !rendered.contains("secret-mut")
                && rendered.contains("<redacted>")
        );
        assert!(locale::resolve_storefront("", true, None).is_err());
        assert_eq!(
            locale::resolve_storefront("", true, Some("gb")).unwrap(),
            "gb"
        );
    }

    #[test]
    fn status_mapping_keeps_retry_after_and_hides_bodies() {
        assert!(matches!(
            map_http_status(401, None),
            Some(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            map_http_status(403, None),
            Some(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            map_http_status(404, None),
            Some(lyra_core::Error::NotFound)
        ));
        let limited = map_http_status(429, Some(Duration::from_secs(30))).expect("429");
        let text = limited.to_string();
        assert!(text.contains("429") && text.contains("30") && !text.contains("eyJ"));
        assert_eq!(parse_retry_after(" 12 "), Some(Duration::from_secs(12)));
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(
            parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", 784111777),
            Some(Duration::from_secs(0))
        );
        assert_eq!(
            parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", 784111767),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            retry_delay(1, 429, Some(Duration::from_secs(120))),
            RETRY_CAP
        );
        assert!(retry_delay(1, 500, None) <= RETRY_CAP);
    }

    #[test]
    fn pagination_stops_on_a_loop_and_refuses_off_host_next() {
        let mut seen = HashSet::new();
        let first = accept_page_url("/v1/me/library/songs?offset=0", &mut seen)
            .unwrap()
            .unwrap();
        assert!(first.starts_with("https://amp-api.music.apple.com/"));
        assert!(
            accept_page_url(&first, &mut seen)
                .unwrap_err()
                .to_string()
                .contains("pagination loop")
        );

        let mut seen = HashSet::new();
        assert!(
            accept_page_url("https://evil.example/next?token=secret-token", &mut seen)
                .unwrap()
                .is_none()
        );

        static N: AtomicU64 = AtomicU64::new(1);
        let pages = paginate("/v1/catalog/us/albums", |_| {
            Ok(serde_json::json!({
                "data": [{"id": "1"}],
                "next": format!("/v1/catalog/us/albums?cursor={}", N.fetch_add(1, Ordering::Relaxed))
            }))
        })
        .unwrap();
        assert_eq!(pages.len(), MAX_PAGES);
    }

    #[test]
    fn redirects_stay_on_the_allowed_host() {
        assert!(api_host_allowed(
            "https://amp-api.music.apple.com/v1/catalog/us/songs/1"
        ));
        assert!(!api_host_allowed("http://amp-api.music.apple.com/v1"));
        assert!(!api_host_allowed(
            "https://user:secret-token@amp-api.music.apple.com/v1"
        ));
        assert!(!api_host_allowed("https://evil.example/v1"));
        assert_eq!(
            resolve_redirect(
                "https://amp-api.music.apple.com/v1/catalog/us/songs/1",
                "/v1/catalog/us/songs/2"
            )
            .as_deref(),
            Some("https://amp-api.music.apple.com/v1/catalog/us/songs/2")
        );
        assert!(!https_no_userinfo("http://example.test/art.jpg"));
        assert!(!https_no_userinfo("https://user@example.test/art.jpg"));
        assert!(https_no_userinfo("https://example.test/art.jpg"));
    }

    #[test]
    fn home_shows_recently_played_once_in_every_language() {
        let mut shelves = map::map_recommendation_list(&[serde_json::json!({
            "id": "6-27s5hU6azhJY",
            "type": "personal-recommendation",
            "attributes": {
                "kind": "recently-played",
                "title": {"stringForDisplay": "Zuletzt gespielt"}
            },
            "relationships": {"contents": {"data": [
                {"id": "1", "type": "albums", "attributes": {"name": "Old"}}
            ]}}
        })]);
        let recent = Shelf {
            id: map::RECENTLY_PLAYED.into(),
            title: "Recently Played".into(),
            items: Vec::new(),
        };
        merge_home_shelves(&mut shelves, Some(recent));
        assert_eq!(shelves.len(), 1);
        assert_eq!(shelves[0].title, "Zuletzt gespielt");
    }

    #[test]
    fn merge_home_shelves_orders_recently_played_and_drops_heavy_rotation() {
        let make = |id: &str, title: &str| Shelf {
            id: id.into(),
            title: title.into(),
            items: Vec::new(),
        };
        let mut shelves = vec![
            make("top", "Top Picks for You"),
            make("rec-hr", "Heavy Rotation"),
            make("mfy", "Made for You"),
        ];
        merge_home_shelves(
            &mut shelves,
            Some(make("recently-played", "Recently Played")),
        );
        let titles: Vec<_> = shelves.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Top Picks for You", "Recently Played", "Made for You"]
        );

        let item = |id: &str| {
            Item::Album(Album {
                id: id.into(),
                ..Default::default()
            })
        };
        let mut stale = vec![
            make("mfy", "Made for You"),
            Shelf {
                items: vec![item("old")],
                ..make("rec-rp", "Recently Played")
            },
        ];
        merge_home_shelves(
            &mut stale,
            Some(Shelf {
                items: vec![item("new"), item("old")],
                ..make("recently-played", "Recently Played")
            }),
        );
        assert_eq!(stale.len(), 2);
        assert_eq!(
            stale[1].items.iter().map(Item::id).collect::<Vec<_>>(),
            ["new", "old"]
        );
        merge_home_shelves(&mut stale, None);
        assert_eq!(stale[1].items.len(), 2);

        let mut no_top = vec![make("mfy", "Made for You")];
        merge_home_shelves(
            &mut no_top,
            Some(make("recently-played", "Recently Played")),
        );
        assert_eq!(no_top[0].title, "Recently Played");
    }

    #[test]
    fn library_album_and_artist_ids_require_user_and_recent_types_cover_containers() {
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            Catalog::album(&signed_out, "l.12345"),
            Err(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            Catalog::artist(&signed_out, "r.12345"),
            Err(lyra_core::Error::Unauthorized)
        ));
        for required in [
            "albums",
            "library-albums",
            "playlists",
            "library-playlists",
            "stations",
            "artists",
        ] {
            assert!(RECENTLY_PLAYED_TYPES.split(',').any(|t| t == required));
        }
        let mut rec = serde_json::json!({ "relationships": { "contents": { "next": "/v1/me/recommendations/1/contents?offset=10" } } });
        append_relationship(&mut rec, "contents", vec![serde_json::json!({"id": "1"})]);
        assert_eq!(
            rec.pointer("/relationships/contents/data")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn expand_recommendation_enforces_budget_and_only_aborts_on_session_expired() {
        let mut tree = serde_json::json!({
            "id": "rec-root",
            "relationships": {
                "contents": { "data": [{ "id": "a0" }], "next": "/v1/me/recommendations/root/contents?offset=1" },
                "recommendations": {
                    "data": [
                        { "id": "rec-c1", "relationships": { "contents": { "data": [], "next": "/v1/me/recommendations/c1/contents?offset=1" } } },
                        { "id": "rec-c2", "relationships": { "contents": { "data": [], "next": "/v1/me/recommendations/c2/contents?offset=1" } } }
                    ],
                    "next": "/v1/me/recommendations/root/recs?offset=2"
                }
            }
        });
        let mut budget = 3;
        let mut calls = 0usize;
        expand_recommendation_with(&mut tree, 0, 2, &mut budget, &mut |url| {
            calls += 1;
            if url.contains("/root/contents") {
                Ok(serde_json::json!({ "data": [{ "id": "a1" }], "next": format!("/v1/me/recommendations/root/contents?offset={}", calls + 1) }))
            } else {
                Err(lyra_core::Error::Network("HTTP 500".into()))
            }
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(budget, 0);
        assert_eq!(
            tree.pointer("/relationships/contents/data")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(3)
        );

        let mut expired_rec = serde_json::json!({ "id": "rec-exp", "relationships": { "contents": { "next": "/v1/me/recommendations/exp/contents?offset=1" } } });
        let mut budget = 4;
        assert!(matches!(
            expand_recommendation_with(&mut expired_rec, 0, 2, &mut budget, &mut |_| Err(
                lyra_core::Error::SessionExpired
            )),
            Err(lyra_core::Error::SessionExpired)
        ));
    }
}

#[cfg(test)]
mod lyric_fetch_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn page(json: &str) -> ApiPage<RawLyricsItem> {
        serde_json::from_str(json).unwrap()
    }

    fn requested(calls: Arc<Mutex<Vec<String>>>) -> Vec<String> {
        let mut calls = calls.lock().unwrap().clone();
        calls.sort();
        calls
    }

    fn wait_for_calls(calls: &Arc<Mutex<Vec<String>>>, expected: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while calls.lock().unwrap().len() < expected && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn failed(err: lyra_core::Error) -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
        Err(DeferredFetchError::Failed(err))
    }

    fn unexpected_refusal(_: AuthHeaders) -> lyra_core::Error {
        lyra_core::Error::Other("unexpected lyric refusal".into())
    }

    #[test]
    fn prefers_syllables_and_falls_back_on_empty_resources() {
        for has_syllables in [true, false] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let syllable_calls = Arc::clone(&calls);
            let line_calls = Arc::clone(&calls);
            let got = fetch_lyrics(
                move || -> lyra_core::Result<ApiPage<RawLyricsItem>> {
                    syllable_calls
                        .lock()
                        .unwrap()
                        .push("syllable-lyrics".into());
                    if !has_syllables {
                        return Ok(page(r#"{"data":[]}"#));
                    }
                    Ok(page(
                        r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Syllable</p>"}}]}"#,
                    ))
                },
                move || -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
                    line_calls.lock().unwrap().push("lyrics".into());
                    Ok(page(
                        r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Line</p>"}}]}"#,
                    ))
                },
                unexpected_refusal,
            )
            .unwrap();
            assert_eq!(
                got.lines[0].text,
                if has_syllables { "Syllable" } else { "Line" }
            );
            wait_for_calls(&calls, 2);
            assert_eq!(requested(calls), ["lyrics", "syllable-lyrics"]);
        }
    }

    #[test]
    fn a_syllable_server_error_still_tries_line_lyrics() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let syllable_calls = Arc::clone(&calls);
        let line_calls = Arc::clone(&calls);
        let got = fetch_lyrics(
            move || -> lyra_core::Result<ApiPage<RawLyricsItem>> {
                syllable_calls
                    .lock()
                    .unwrap()
                    .push("syllable-lyrics".into());
                Err(lyra_core::Error::Network("HTTP 500".into()))
            },
            move || -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
                line_calls.lock().unwrap().push("lyrics".into());
                Ok(page(
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Hello</p>"}}]}"#,
                ))
            },
            unexpected_refusal,
        )
        .unwrap();
        assert_eq!(got.lines[0].text, "Hello");
        wait_for_calls(&calls, 2);
        assert_eq!(requested(calls), ["lyrics", "syllable-lyrics"]);

        for err_msg in ["HTTP 429; retry after 30s", "connection reset"] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let syllable_calls = Arc::clone(&calls);
            let line_calls = Arc::clone(&calls);
            let result = fetch_lyrics(
                move || -> lyra_core::Result<ApiPage<RawLyricsItem>> {
                    syllable_calls
                        .lock()
                        .unwrap()
                        .push("syllable-lyrics".into());
                    Err(lyra_core::Error::Network(err_msg.into()))
                },
                move || -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
                    line_calls.lock().unwrap().push("lyrics".into());
                    Ok(page(
                        r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Line</p>"}}]}"#,
                    ))
                },
                unexpected_refusal,
            );
            assert!(
                matches!(&result, Err(lyra_core::Error::Network(msg)) if msg.as_str() == err_msg),
                "rate limits/offline keep the syllable error even when line lyrics succeed"
            );
            wait_for_calls(&calls, 2);
            assert_eq!(requested(calls), ["lyrics", "syllable-lyrics"]);
        }
    }

    #[test]
    fn line_lyric_failure_preserves_the_previous_fallback_error() {
        let result = fetch_lyrics(
            || -> lyra_core::Result<ApiPage<RawLyricsItem>> {
                Err(lyra_core::Error::Network("HTTP 500".into()))
            },
            || -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
                failed(lyra_core::Error::NotFound)
            },
            unexpected_refusal,
        );
        assert!(matches!(
            result,
            Err(lyra_core::Error::Network(ref msg)) if msg.as_str() == "HTTP 500"
        ));

        let result = fetch_lyrics(
            || -> lyra_core::Result<ApiPage<RawLyricsItem>> { Err(lyra_core::Error::NotFound) },
            || -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
                failed(lyra_core::Error::Network("HTTP 500".into()))
            },
            unexpected_refusal,
        );
        assert!(matches!(
            result,
            Err(lyra_core::Error::Network(ref msg)) if msg.as_str() == "HTTP 500"
        ));

        let result = fetch_lyrics(
            || -> lyra_core::Result<ApiPage<RawLyricsItem>> { Err(lyra_core::Error::NotFound) },
            || -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
                failed(lyra_core::Error::NotFound)
            },
            unexpected_refusal,
        );
        assert!(matches!(result, Err(lyra_core::Error::NotFound)));
    }

    #[test]
    fn deferred_line_refusal_only_resolves_when_fallback_is_needed() {
        fn refused() -> Result<ApiPage<RawLyricsItem>, DeferredFetchError> {
            Err(DeferredFetchError::Refused(AuthHeaders {
                authorization: Arc::from("Bearer test"),
                media_user_token: None,
            }))
        }
        let got = fetch_lyrics(
            || -> lyra_core::Result<ApiPage<RawLyricsItem>> {
                Ok(page(
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Syllable</p>"}}]}"#,
                ))
            },
            refused,
            unexpected_refusal,
        )
        .unwrap();
        assert_eq!(got.lines[0].text, "Syllable");

        let result = fetch_lyrics(
            || -> lyra_core::Result<ApiPage<RawLyricsItem>> { Err(lyra_core::Error::NotFound) },
            refused,
            |_| lyra_core::Error::SessionExpired,
        );
        assert!(matches!(result, Err(lyra_core::Error::SessionExpired)));
    }
}

#[cfg(test)]
mod network_and_cache_tests {
    use super::*;
    use lyra_core::CreatePlaylistOutcome;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    /// Makes a [`FakeAmp`] hold each request until enough of them have arrived, which only
    /// happens when they are sent at the same time.
    struct Overlap {
        arrived: Mutex<usize>,
        more: Condvar,
        /// For each request, how many must have arrived before it is answered.
        needed: &'static [usize],
    }

    impl Overlap {
        fn new(needed: &'static [usize]) -> Self {
            Self {
                arrived: Mutex::new(0),
                more: Condvar::new(),
                needed,
            }
        }

        fn reached(&self, seq: usize) -> bool {
            let needed = self.needed.get(seq).copied().unwrap_or(0);
            let mut arrived = self.arrived.lock().unwrap();
            *arrived += 1;
            self.more.notify_all();
            let wait = Duration::from_secs(5);
            let (_arrived, wait) = self
                .more
                .wait_timeout_while(arrived, wait, |n| *n < needed)
                .unwrap();
            !wait.timed_out()
        }
    }

    enum FakeReply {
        Response(u16, String),
        Raw(Vec<u8>),
    }

    struct FakeAmp {
        base: String,
        port: u16,
        paths: Arc<Mutex<Vec<(String, String)>>>,
        bodies: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl FakeAmp {
        fn start(
            handler: impl Fn(&str, &str, usize) -> Option<(u16, String)> + Send + Sync + 'static,
        ) -> Self {
            Self::start_with(move |method, target, seq| {
                handler(method, target, seq).map(|(status, body)| FakeReply::Response(status, body))
            })
        }

        fn start_raw(
            handler: impl Fn(&str, &str, usize) -> Option<Vec<u8>> + Send + Sync + 'static,
        ) -> Self {
            Self::start_with(move |method, target, seq| {
                handler(method, target, seq).map(FakeReply::Raw)
            })
        }

        fn start_with(
            handler: impl Fn(&str, &str, usize) -> Option<FakeReply> + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let paths = Arc::new(Mutex::new(Vec::new()));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let counter = Arc::new(AtomicUsize::new(0));
            let handler = Arc::new(handler);
            let (paths_bg, bodies_bg, stop_bg) =
                (Arc::clone(&paths), Arc::clone(&bodies), Arc::clone(&stop));
            let join = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let (handler, paths, bodies, counter) = (
                        Arc::clone(&handler),
                        Arc::clone(&paths_bg),
                        Arc::clone(&bodies_bg),
                        Arc::clone(&counter),
                    );
                    thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let Some((method, target, body)) = read_req(&stream) else {
                            return;
                        };
                        let seq = counter.fetch_add(1, Ordering::SeqCst);
                        paths.lock().unwrap().push((method.clone(), target.clone()));
                        bodies.lock().unwrap().push(body);
                        if let Some(reply) = handler(&method, &target, seq) {
                            match reply {
                                FakeReply::Response(status, body) => {
                                    write_resp(&stream, status, &body);
                                }
                                FakeReply::Raw(bytes) => {
                                    let _ = stream.write_all(&bytes);
                                    let _ = stream.flush();
                                }
                            }
                        }
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                port,
                paths,
                bodies,
                stop,
                join: Some(join),
            }
        }

        fn count_matching(&self, needle: &str) -> usize {
            self.paths
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| p.contains(needle))
                .count()
        }

        fn count_method(&self, method: &str) -> usize {
            self.paths
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == method)
                .count()
        }

        fn total_requests(&self) -> usize {
            self.paths.lock().unwrap().len()
        }
        fn clear_requests(&self) {
            self.paths.lock().unwrap().clear();
            self.bodies.lock().unwrap().clear();
        }
        fn request_bodies(&self) -> Vec<String> {
            self.bodies.lock().unwrap().clone()
        }
    }

    impl Drop for FakeAmp {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn read_req(mut stream: &TcpStream) -> Option<(String, String, String)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = head.lines();
        let mut parts = lines.next()?.split_whitespace();
        let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
        let content_len: usize = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body_end = (header_end + content_len).min(buf.len());
        let body = String::from_utf8_lossy(&buf[header_end..body_end]).into_owned();
        Some((method, target, body))
    }

    fn write_resp(mut stream: &TcpStream, status: u16, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    fn raw_response(status: u16, body: &str, content_length: usize) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes()
    }

    fn truncated_response(status: u16, body: &str) -> Vec<u8> {
        raw_response(status, body, body.len() + 64)
    }

    fn test_agent(recv_timeout: Duration) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_resolve(Some(Duration::from_secs(2)))
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_recv_response(Some(recv_timeout))
            .timeout_global(Some(Duration::from_secs(5)))
            .https_only(false)
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into()
    }

    fn test_client(base: &str, storefront: &str) -> AppleMusic {
        AppleMusic::with_test_base(
            Credentials {
                developer_token: "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxOTk5OTk5OTk5fQ.sig".into(),
                media_user_token: "mut-test".into(),
                storefront: storefront.into(),
            },
            base.to_string(),
            test_agent(Duration::from_secs(2)),
        )
    }

    fn wait_for_request_count(server: &FakeAmp, expected: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while server.total_requests() < expected && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            server.total_requests(),
            expected,
            "timed out waiting for {expected} requests"
        );
    }

    #[test]
    fn favorite_playlist_follows_every_page_in_server_order() {
        // Synthetic library IDs in a deliberately non-alphabetical sequence. A repeat
        // must not disappear merely because the mapped catalog IDs are identical.
        let first = serde_json::json!({
            "data": [{
                "id": "p.favorites",
                "type": "library-playlists",
                "attributes": {"name": "Favorite Songs"},
                "relationships": { "tracks": {
                    "data": [
                        {"type":"library-songs", "id":"i.three", "attributes":{"name":"C", "playParams":{"id":"i.three","catalogId":"103"}}},
                        {"type":"library-songs", "id":"i.one", "attributes":{"name":"A", "playParams":{"id":"i.one","catalogId":"101"}}}
                    ],
                    "next": "/v1/me/library/playlists/p.favorites/tracks?offset=2"
                }}
            }]
        }).to_string();
        let second = serde_json::json!({
            "data": [
                {"type":"library-songs", "id":"i.two", "attributes":{"name":"B", "playParams":{"id":"i.two","catalogId":"102"}}},
                {"type":"library-songs", "id":"i.repeat", "attributes":{"name":"A", "playParams":{"id":"i.repeat","catalogId":"101"}}}
            ],
            "next": "/v1/me/library/playlists/p.favorites/tracks?offset=4"
        }).to_string();
        let third = serde_json::json!({
            "data": [{"type":"library-songs", "id":"i.four", "attributes":{"name":"D", "playParams":{"id":"i.four","catalogId":"104"}}}]
        }).to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/library/playlists/p.favorites?") {
                Some((200, first.clone()))
            } else if path.contains("/tracks?offset=2") {
                Some((200, second.clone()))
            } else if path.contains("/tracks?offset=4") {
                Some((200, third.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let found = client.playlist("p.favorites").unwrap();
        assert!(!found.is_favorites, "no mark from Apple");
        let ids: Vec<_> = found.tracks.iter().map(|track| track.id.as_str()).collect();
        assert_eq!(ids, ["103", "101", "102", "101", "104"]);
        let paths = server.paths.lock().unwrap();
        let track_requests = paths
            .iter()
            .filter(|(_, path)| path.contains("/tracks?offset="))
            .count();
        assert!(
            (2..=4).contains(&track_requests),
            "required pages plus at most one speculative batch: {track_requests}"
        );
    }

    #[test]
    fn playlist_snapshot_is_complete_paged_and_rewrite_replaces_exact_occurrences() {
        let first = serde_json::json!({
            "data": [{
                "id": "p.mine",
                "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true, "tags": []},
                "relationships": {"tracks": {
                    "data": [
                        {"id":"i.a","type":"library-songs","attributes":{"name":"A library","playParams":{"id":"i.a","catalogId":"101"}}},
                        {"id":"101","type":"songs","attributes":{"name":"A catalog","playParams":{"id":"101","kind":"song"}}},
                        {"id":"i.a","type":"library-songs","attributes":{"name":"A library again","playParams":{"id":"i.a","catalogId":"101"}}}
                    ],
                    "next": "/v1/me/library/playlists/p.mine/tracks?offset=3"
                }}
            }]
        })
        .to_string();
        let second = serde_json::json!({
            "data": [
                {"id":"i.b","type":"library-songs","attributes":{"name":"B library","playParams":{"id":"i.b","catalogId":"102"}}}
            ]
        })
        .to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET" && path.starts_with("/v1/me/library/playlists/p.mine?") {
                Some((200, first.clone()))
            } else if method == "GET" && path == "/v1/me/library/playlists/p.mine/tracks?offset=3" {
                Some((200, second.clone()))
            } else if method == "PUT" && path == "/v1/me/library/playlists/p.mine/tracks" {
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let (playlist, refs) = client.playlist_for_update("p.mine").unwrap();
        assert_eq!(playlist.id, "p.mine");
        assert_eq!(playlist.title, "Mine");
        assert!(playlist.is_library && playlist.can_edit);
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| (t.id.as_str(), t.title.as_str()))
                .collect::<Vec<_>>(),
            [
                ("101", "A library"),
                ("101", "A catalog"),
                ("101", "A library again"),
                ("102", "B library")
            ]
        );
        assert_eq!(
            refs,
            vec![
                lyra_core::PlaylistTrackRef {
                    id: "i.a".into(),
                    kind: lyra_core::PlaylistTrackKind::LibrarySong,
                },
                lyra_core::PlaylistTrackRef {
                    id: "101".into(),
                    kind: lyra_core::PlaylistTrackKind::Song,
                },
                lyra_core::PlaylistTrackRef {
                    id: "i.a".into(),
                    kind: lyra_core::PlaylistTrackKind::LibrarySong,
                },
                lyra_core::PlaylistTrackRef {
                    id: "i.b".into(),
                    kind: lyra_core::PlaylistTrackKind::LibrarySong,
                },
            ]
        );
        assert_eq!(server.count_matching("/tracks?offset=3"), 1);
        let first_get = server.paths.lock().unwrap()[0].1.clone();
        assert!(
            first_get.contains("include=tracks%2Ccatalog")
                || first_get.contains("include=tracks,catalog"),
            "{first_get}"
        );
        assert!(
            first_get.contains("extend%5Blibrary-playlists%5D=tags")
                || first_get.contains("extend[library-playlists]=tags"),
            "{first_get}"
        );

        server.clear_requests();
        // Reorder with one duplicate removed: expected is checked against a fresh snapshot first.
        let desired = vec![refs[2].clone(), refs[1].clone()];
        client
            .edit_library_playlist_tracks("p.mine", &refs, &desired)
            .unwrap();
        let paths = server.paths.lock().unwrap().clone();
        let methods: Vec<&str> = paths.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["GET", "GET", "PUT"]);
        assert_eq!(paths[2].1, "/v1/me/library/playlists/p.mine/tracks");
        let body = server.bodies.lock().unwrap()[2].clone();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "data": [
                    {"id": "i.a", "type": "library-songs"},
                    {"id": "101", "type": "songs"}
                ]
            })
        );
    }

    #[test]
    fn playlist_snapshot_rejects_omitted_tracks_relationship_but_accepts_confirmed_empty() {
        let no_relationships = serde_json::json!({
            "data": [{
                "id": "p.mine",
                "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true}
            }]
        })
        .to_string();
        let no_tracks = serde_json::json!({
            "data": [{
                "id": "p.mine",
                "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"catalog": {"data": []}}
            }]
        })
        .to_string();
        let incomplete = |tracks: serde_json::Value| {
            serde_json::json!({
                "data": [{"id":"p.mine","type":"library-playlists",
                          "relationships":{"tracks":tracks}}]
            })
            .to_string()
        };
        for body in [
            no_relationships,
            no_tracks,
            incomplete(serde_json::json!({"href":"/tracks"})),
            incomplete(serde_json::json!({"data":null})),
            incomplete(serde_json::json!({"data":[null]})),
        ] {
            let server = FakeAmp::start(move |method, _, _| {
                if method == "GET" {
                    Some((200, body.clone()))
                } else {
                    Some((202, String::new()))
                }
            });
            let client = test_client(&server.base, "us");
            assert!(matches!(
                client.playlist_for_update("p.mine"),
                Err(lyra_core::Error::Incomplete)
            ));
            assert!(matches!(
                client.edit_library_playlist_tracks("p.mine", &[], &[]),
                Err(lyra_core::Error::Incomplete)
            ));
            assert_eq!(server.count_method("PUT"), 0);
            assert_eq!(server.count_method("GET"), 2);
        }

        let confirmed_empty = serde_json::json!({
            "data": [{
                "id": "p.mine",
                "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {"data": []}}
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |method, _, _| {
            if method == "GET" {
                Some((200, confirmed_empty.clone()))
            } else if method == "PUT" {
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let (playlist, refs) = client.playlist_for_update("p.mine").unwrap();
        assert_eq!(playlist.id, "p.mine");
        assert!(playlist.tracks.is_empty());
        assert!(refs.is_empty());
        client
            .edit_library_playlist_tracks("p.mine", &[], &[])
            .unwrap();
        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(
            paths
                .iter()
                .map(|(method, _)| method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "GET", "PUT"]
        );
        let body: serde_json::Value =
            serde_json::from_str(&server.bodies.lock().unwrap()[2]).unwrap();
        assert_eq!(body, serde_json::json!({"data": []}));
    }

    #[test]
    fn playlist_rewrite_rejects_stale_readonly_incomplete_and_duplicate_changes_without_put() {
        let page_with = |tracks: serde_json::Value, can_edit: bool| {
            serde_json::json!({
                "data": [{
                    "id": "p.mine",
                    "type": "library-playlists",
                    "attributes": {"name": "Mine", "canEdit": can_edit, "tags": []},
                    "relationships": {"tracks": {"data": tracks}}
                }]
            })
            .to_string()
        };
        let a = serde_json::json!({"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}});
        let b = serde_json::json!({"id":"102","type":"songs","attributes":{"name":"B","playParams":{"id":"102","kind":"song"}}});
        let ref_a = lyra_core::PlaylistTrackRef {
            id: "101".into(),
            kind: lyra_core::PlaylistTrackKind::Song,
        };
        let ref_b = lyra_core::PlaylistTrackRef {
            id: "102".into(),
            kind: lyra_core::PlaylistTrackKind::Song,
        };

        // Fresh server list is [B, A] but the user acted on [A, B].
        let current = page_with(serde_json::json!([b, a]), true);
        let server = FakeAmp::start(move |method, _, _| {
            if method == "GET" {
                Some((200, current.clone()))
            } else {
                Some((202, String::new()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(matches!(
            client.edit_library_playlist_tracks(
                "p.mine",
                &[ref_a.clone(), ref_b.clone()],
                &[ref_b.clone(), ref_a.clone()]
            ),
            Err(lyra_core::Error::Conflict)
        ));
        assert_eq!(server.count_method("PUT"), 0);
        // Attempting to add a track is rejected too.
        assert!(matches!(
            client.edit_library_playlist_tracks(
                "p.mine",
                &[ref_b.clone(), ref_a.clone()],
                &[ref_b, ref_a.clone(), ref_a.clone()]
            ),
            Err(lyra_core::Error::Conflict)
        ));
        assert_eq!(server.count_method("PUT"), 0);

        // Read-only and favorite lists never reach PUT.
        for (tracks, can_edit) in [
            (serde_json::json!([a.clone()]), false),
            (serde_json::json!([a.clone()]), true),
        ] {
            let mut body =
                serde_json::from_str::<serde_json::Value>(&page_with(tracks, can_edit)).unwrap();
            if can_edit {
                body["data"][0]["attributes"]["tags"] = serde_json::json!(["favorited"]);
            }
            let readonly = body.to_string();
            let server = FakeAmp::start(move |method, _, _| {
                if method == "GET" {
                    Some((200, readonly.clone()))
                } else {
                    Some((202, String::new()))
                }
            });
            let client = test_client(&server.base, "us");
            assert!(matches!(
                client.edit_library_playlist_tracks(
                    "p.mine",
                    std::slice::from_ref(&ref_a),
                    std::slice::from_ref(&ref_a)
                ),
                Err(lyra_core::Error::ReadOnly)
            ));
            assert_eq!(server.count_method("PUT"), 0);
        }

        // A failed or incomplete later page rejects the whole snapshot.
        let first = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {
                    "data": [a.clone()],
                    "next": "/v1/me/library/playlists/p.mine/tracks?offset=1"
                }}
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET" && path.contains("offset=1") {
                Some((500, "{}".into()))
            } else if method == "GET" {
                Some((200, first.clone()))
            } else {
                Some((202, String::new()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(matches!(
            client.playlist_for_update("p.mine"),
            Err(lyra_core::Error::Incomplete)
        ));
        assert_eq!(server.count_method("PUT"), 0);

        // An unknown resource type is not silently dropped.
        let unknown = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {"data": [
                    {"id":"x","type":"music-movies"}
                ]}}
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, _, _| Some((200, unknown.clone())));
        let client = test_client(&server.base, "us");
        assert!(matches!(
            client.playlist_for_update("p.mine"),
            Err(lyra_core::Error::Incomplete)
        ));
    }

    #[test]
    fn playlist_rewrite_put_failure_is_not_replayed_and_http_conflict_is_typed() {
        let first = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {"data": [
                    {"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}},
                    {"id":"102","type":"songs","attributes":{"name":"B","playParams":{"id":"102","kind":"song"}}}
                ]}}
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |method, _, _| {
            if method == "GET" {
                Some((200, first.clone()))
            } else {
                Some((500, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let (_, refs) = client.playlist_for_update("p.mine").unwrap();
        let desired = vec![refs[1].clone(), refs[0].clone()];
        assert!(matches!(
            client.edit_library_playlist_tracks("p.mine", &refs, &desired),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(
            server.count_method("PUT"),
            1,
            "ambiguous write must not be replayed"
        );

        let conflict = FakeAmp::start(|method, _, _| {
            if method == "GET" {
                Some((200, serde_json::json!({
                    "data": [{
                        "id": "p.mine", "type": "library-playlists",
                        "attributes": {"name": "Mine", "canEdit": true},
                        "relationships": {"tracks": {"data": [
                            {"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}}
                        ]}}
                    }]
                }).to_string()))
            } else {
                Some((409, "{}".into()))
            }
        });
        let client = test_client(&conflict.base, "us");
        let (_, refs) = client.playlist_for_update("p.mine").unwrap();
        assert!(matches!(
            client.edit_library_playlist_tracks("p.mine", &refs, &refs),
            Err(lyra_core::Error::Conflict)
        ));
        assert_eq!(conflict.count_method("PUT"), 1);
    }

    #[test]
    fn guarded_playlist_rewrite_runs_guard_after_get_and_before_single_put() {
        let page = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {"data": [
                    {"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}},
                    {"id":"102","type":"songs","attributes":{"name":"B","playParams":{"id":"102","kind":"song"}}}
                ]}}
            }]
        })
        .to_string();
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_events = Arc::clone(&events);
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET" && path.starts_with("/v1/me/library/playlists/p.mine?") {
                server_events.lock().unwrap().push("GET".into());
                Some((200, page.clone()))
            } else if method == "PUT" && path == "/v1/me/library/playlists/p.mine/tracks" {
                server_events.lock().unwrap().push("PUT".into());
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let (_, refs) = client.playlist_for_update("p.mine").unwrap();
        let desired = vec![refs[1].clone(), refs[0].clone()];
        events.lock().unwrap().clear();
        server.clear_requests();
        let guard_events = Arc::clone(&events);
        let guard = move || {
            guard_events.lock().unwrap().push("GUARD".into());
            Ok::<(), lyra_core::Error>(())
        };
        client
            .edit_library_playlist_tracks_guarded("p.mine", &refs, &desired, &guard)
            .unwrap();
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["GET", "GUARD", "PUT"]
        );
        assert_eq!(server.count_method("GET"), 1);
        assert_eq!(server.count_method("PUT"), 1);
        let bodies = server.request_bodies();
        let body: serde_json::Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "data": [
                    {"id": "102", "type": "songs"},
                    {"id": "101", "type": "songs"}
                ]
            })
        );
    }

    #[test]
    fn guarded_playlist_rewrite_cancellation_after_get_skips_put() {
        let page = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {"data": [
                    {"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}},
                    {"id":"102","type":"songs","attributes":{"name":"B","playParams":{"id":"102","kind":"song"}}}
                ]}}
            }]
        })
        .to_string();
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_events = Arc::clone(&events);
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET" && path.starts_with("/v1/me/library/playlists/p.mine?") {
                server_events.lock().unwrap().push("GET".into());
                Some((200, page.clone()))
            } else if method == "PUT" {
                server_events.lock().unwrap().push("PUT".into());
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let refs = vec![
            lyra_core::PlaylistTrackRef {
                id: "101".into(),
                kind: lyra_core::PlaylistTrackKind::Song,
            },
            lyra_core::PlaylistTrackRef {
                id: "102".into(),
                kind: lyra_core::PlaylistTrackKind::Song,
            },
        ];
        let desired = vec![refs[1].clone(), refs[0].clone()];
        let guard_events = Arc::clone(&events);
        let guard = move || {
            guard_events.lock().unwrap().push("GUARD".into());
            Err(lyra_core::Error::Unauthorized)
        };
        assert!(matches!(
            client.edit_library_playlist_tracks_guarded("p.mine", &refs, &desired, &guard),
            Err(lyra_core::Error::Unauthorized)
        ));
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["GET", "GUARD"]
        );
        assert_eq!(server.count_method("PUT"), 0);
        assert!(!client.session_ended());
    }

    #[test]
    fn guarded_playlist_rewrite_rejects_a_list_changed_between_pages_without_put() {
        let first = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {
                    "data": [
                        {"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}}
                    ],
                    "next": "/v1/me/library/playlists/p.mine/tracks?offset=3"
                }}
            }]
        })
        .to_string();
        let second = serde_json::json!({
            "data": [
                {"id":"102","type":"songs","attributes":{"name":"B","playParams":{"id":"102","kind":"song"}}}
            ]
        })
        .to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET" && path.starts_with("/v1/me/library/playlists/p.mine?") {
                Some((200, first.clone()))
            } else if method == "GET" && path == "/v1/me/library/playlists/p.mine/tracks?offset=3" {
                Some((200, second.clone()))
            } else if method == "PUT" {
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let expected = vec![lyra_core::PlaylistTrackRef {
            id: "101".into(),
            kind: lyra_core::PlaylistTrackKind::Song,
        }];
        let guard_called = Arc::new(AtomicBool::new(false));
        let called = Arc::clone(&guard_called);
        let guard = move || {
            called.store(true, Ordering::SeqCst);
            Ok::<(), lyra_core::Error>(())
        };
        assert!(matches!(
            client.edit_library_playlist_tracks_guarded("p.mine", &expected, &expected, &guard,),
            Err(lyra_core::Error::Conflict)
        ));
        assert!(!guard_called.load(Ordering::SeqCst));
        assert_eq!(server.count_method("GET"), 2);
        assert_eq!(server.count_method("PUT"), 0);
    }

    #[test]
    fn guarded_playlist_rewrite_never_replays_put_after_401() {
        let page = serde_json::json!({
            "data": [{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Mine", "canEdit": true},
                "relationships": {"tracks": {"data": [
                    {"id":"101","type":"songs","attributes":{"name":"A","playParams":{"id":"101","kind":"song"}}},
                    {"id":"102","type":"songs","attributes":{"name":"B","playParams":{"id":"102","kind":"song"}}}
                ]}}
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |method, _, _| {
            if method == "GET" {
                Some((200, page.clone()))
            } else if method == "PUT" {
                Some((401, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let (_, refs) = client.playlist_for_update("p.mine").unwrap();
        let desired = vec![refs[1].clone(), refs[0].clone()];
        let allow = || -> lyra_core::Result<()> { Ok(()) };
        assert!(matches!(
            client.edit_library_playlist_tracks_guarded("p.mine", &refs, &desired, &allow),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert_eq!(
            server.count_method("PUT"),
            1,
            "401 must not replay a rewrite"
        );
        assert!(client.session_ended());
    }

    #[test]
    fn delete_playlist_uses_exact_url_and_does_not_replay_failed_delete() {
        let ok = FakeAmp::start(|method, _, _| {
            if method == "DELETE" {
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&ok.base, "us");
        client.delete_library_playlist("p.a/b").unwrap();
        let paths = ok.paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].0, "DELETE");
        assert_eq!(paths[0].1, "/v1/me/library/playlists/p.a%2Fb");

        let failed = FakeAmp::start(|method, _, _| {
            if method == "DELETE" {
                Some((500, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&failed.base, "us");
        assert!(matches!(
            client.delete_library_playlist("p.mine"),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(failed.count_method("DELETE"), 1);
    }

    #[test]
    fn create_playlist_prefers_atomic_relationships_then_links() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Harbour Lights","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some((201, created.clone()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                Some((200, r#"{"data":[]}"#.into()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                Some((204, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let tracks = vec![
            Track {
                id: "907242702".into(),
                title: "Halo".into(),
                ..Track::default()
            },
            Track {
                id: "i.4Xk".into(),
                title: "Library Only".into(),
                ..Track::default()
            },
        ];
        let outcome = client
            .create_library_playlist_outcome("Harbour Lights", Some("Night drives"), &tracks)
            .unwrap();
        let CreatePlaylistOutcome::Complete(playlist) = outcome else {
            panic!("expected complete create");
        };
        assert_eq!(playlist.id, "p.new");
        assert_eq!(playlist.has_catalog, Some(true));
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["907242702", "i.4Xk"]
        );
        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(
            paths,
            vec![
                ("POST".into(), "/v1/me/library/playlists".into()),
                (
                    "POST".into(),
                    "/v1/me/library/playlists/p.new/catalog".into()
                ),
            ],
            "atomic creation must not append tracks separately"
        );
        let bodies = server.request_bodies();
        let create: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(
            create,
            serde_json::json!({
                "attributes": {
                    "name": "Harbour Lights",
                    "description": "Night drives"
                },
                "relationships": {
                    "tracks": {
                        "data": [
                            {"id": "907242702", "type": "songs"},
                            {"id": "i.4Xk", "type": "library-songs"}
                        ]
                    }
                }
            })
        );
        assert!(create.get("data").is_none());
        assert!(create.get("type").is_none());
        assert_eq!(bodies[1], "{}");
        assert!(!bodies.join(" ").contains("mut-test"));
    }

    #[test]
    fn create_playlist_falls_back_to_flat_after_definitive_atomic_400() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Harbour Lights","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let server = FakeAmp::start(move |method, path, seq| {
            if method == "POST" && path == "/v1/me/library/playlists" && seq == 0 {
                Some((400, "{}".into()))
            } else if method == "POST" && path == "/v1/me/library/playlists" {
                Some((201, created.clone()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                Some((200, r#"{"data":[]}"#.into()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                Some((204, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "907242702".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        let outcome = client
            .create_library_playlist_outcome(
                "Harbour Lights",
                Some("Night drives"),
                std::slice::from_ref(&track),
            )
            .unwrap();
        let CreatePlaylistOutcome::Complete(playlist) = outcome else {
            panic!("expected complete fallback create");
        };
        assert_eq!(playlist.id, "p.new");
        assert_eq!(playlist.has_catalog, Some(true));
        assert_eq!(playlist.tracks.len(), 1);
        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(
            paths,
            vec![
                ("POST".into(), "/v1/me/library/playlists".into()),
                ("POST".into(), "/v1/me/library/playlists".into()),
                (
                    "POST".into(),
                    "/v1/me/library/playlists/p.new/catalog".into()
                ),
                (
                    "POST".into(),
                    "/v1/me/library/playlists/p.new/tracks".into()
                ),
            ]
        );
        let bodies = server.request_bodies();
        let atomic: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert!(atomic.get("relationships").is_some());
        let flat: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(
            flat,
            serde_json::json!({
                "attributes": {
                    "name": "Harbour Lights",
                    "description": "Night drives"
                }
            })
        );
        assert!(flat.get("relationships").is_none());
        let append: serde_json::Value = serde_json::from_str(&bodies[3]).unwrap();
        assert_eq!(
            append,
            serde_json::json!({
                "data": [{"id": "907242702", "type": "songs"}]
            })
        );
    }

    #[test]
    fn create_playlist_response_unreadable_refreshes_instead_of_falling_back() {
        let server = FakeAmp::start(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some((201, r#"{"data":"oops"}"#.into()))
            } else {
                Some((204, String::new()))
            }
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        let outcome = client
            .create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track))
            .unwrap();
        assert!(matches!(
            outcome,
            CreatePlaylistOutcome::ResponseUnreadable(_)
        ));
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
        assert_eq!(server.count_matching("/catalog"), 0);
        assert_eq!(server.count_matching("/tracks"), 0);
        assert!(matches!(
            client.create_library_playlist("Mix", None, std::slice::from_ref(&track)),
            Err(lyra_core::Error::Other(_) | lyra_core::Error::NotFound)
        ));
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 2);
        assert_eq!(server.count_matching("/tracks"), 0);
    }

    #[test]
    fn create_playlist_link_failure_keeps_the_created_playlist_and_never_replays_create() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Empty","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some((201, created.clone()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                Some((500, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let outcome = client
            .create_library_playlist_outcome("Empty", None, &[])
            .unwrap();
        let CreatePlaylistOutcome::Complete(playlist) = outcome else {
            panic!("expected complete create");
        };
        assert_eq!(playlist.id, "p.new");
        assert_eq!(
            playlist.has_catalog,
            Some(false),
            "pin action must retry the catalog link if creation's link failed"
        );
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 2);
        assert_eq!(server.count_matching("/catalog"), 1);
        assert_eq!(server.count_matching("/tracks"), 0);
        let create_bodies = server
            .request_bodies()
            .into_iter()
            .filter(|body| body.contains("attributes"))
            .count();
        assert_eq!(create_bodies, 1, "the create request is not replayed");
    }

    #[test]
    fn create_playlist_append_failure_preserves_created_playlist_without_retry() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Mix","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let server = FakeAmp::start(move |method, path, seq| {
            if method == "POST" && path == "/v1/me/library/playlists" && seq == 0 {
                Some((400, "{}".into()))
            } else if method == "POST" && path == "/v1/me/library/playlists" {
                Some((201, created.clone()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                Some((200, r#"{"data":[]}"#.into()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                Some((500, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        let outcome = client
            .create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track))
            .unwrap();
        let CreatePlaylistOutcome::TracksIncomplete { playlist, error } = outcome else {
            panic!("expected partial playlist");
        };
        assert_eq!(playlist.id, "p.new");
        assert_eq!(playlist.has_catalog, Some(true));
        assert!(
            playlist.tracks.is_empty(),
            "unconfirmed tracks must not be filled into the known server playlist"
        );
        assert!(matches!(error, lyra_core::Error::Network(_)));
        assert_eq!(
            server
                .paths
                .lock()
                .unwrap()
                .iter()
                .map(|(m, p)| (m.as_str(), p.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("POST", "/v1/me/library/playlists"),
                ("POST", "/v1/me/library/playlists"),
                ("POST", "/v1/me/library/playlists/p.new/catalog"),
                ("POST", "/v1/me/library/playlists/p.new/tracks"),
            ],
            "only the definite 400 fallback creates again; append failure never repeats create"
        );
    }

    #[test]
    fn create_playlist_errors_do_not_speculatively_fallback() {
        let server = FakeAmp::start(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some((500, "{}".into()))
            } else {
                Some((204, String::new()))
            }
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        assert!(matches!(
            client.create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track)),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
        assert_eq!(server.count_matching("/catalog"), 0);
        assert_eq!(server.count_matching("/tracks"), 0);
    }

    #[test]
    fn create_playlist_gateway_timeout_is_ambiguous_and_never_replayed() {
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        for tracks in [vec![track.clone()], Vec::new()] {
            let server = FakeAmp::start(|method, path, _| {
                if method == "POST" && path == "/v1/me/library/playlists" {
                    Some((504, "{}".into()))
                } else {
                    Some((404, "{}".into()))
                }
            });
            let client = test_client(&server.base, "us");
            let outcome = client
                .create_library_playlist_outcome("Mix", None, &tracks)
                .unwrap();
            let CreatePlaylistOutcome::ResponseUnreadable(err) = outcome else {
                panic!("504 must stay uncertain for reconciliation");
            };
            assert!(
                matches!(err, lyra_core::Error::Network(ref message) if message == "HTTP 504"),
                "{err}"
            );
            assert_eq!(server.count_method("POST"), 1);
            assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
            assert_eq!(server.count_matching("/catalog"), 0);
            assert_eq!(server.count_matching("/tracks"), 0);
        }
    }

    #[test]
    fn create_playlist_truncated_2xx_is_uncertain_and_never_replayed() {
        let server = FakeAmp::start_raw(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some(truncated_response(201, r#"{"data":[{"id":"p.new""#))
            } else {
                Some(raw_response(404, "{}", 2))
            }
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        let outcome = client
            .create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track))
            .unwrap();
        let CreatePlaylistOutcome::ResponseUnreadable(err) = outcome else {
            panic!("expected uncertain create");
        };
        assert!(matches!(err, lyra_core::Error::Network(_)));
        assert_eq!(server.count_method("POST"), 1);
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
        assert_eq!(server.count_matching("/catalog"), 0);
        assert_eq!(server.count_matching("/tracks"), 0);
    }

    #[test]
    fn create_playlist_flat_path_truncated_2xx_is_uncertain() {
        let server = FakeAmp::start_raw(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some(truncated_response(201, r#"{"data":[{"id":"p.new""#))
            } else {
                Some(raw_response(404, "{}", 2))
            }
        });
        let client = test_client(&server.base, "us");
        let outcome = client
            .create_library_playlist_outcome("Empty", None, &[])
            .unwrap();
        assert!(matches!(
            outcome,
            CreatePlaylistOutcome::ResponseUnreadable(_)
        ));
        assert_eq!(server.count_method("POST"), 1);
        assert_eq!(server.count_matching("/catalog"), 0);
        assert_eq!(server.count_matching("/tracks"), 0);
    }

    #[test]
    fn create_playlist_dropped_response_is_uncertain_and_never_replayed() {
        let server = FakeAmp::start_raw(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                None
            } else {
                Some(raw_response(404, "{}", 2))
            }
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        let outcome = client
            .create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track))
            .unwrap();
        assert!(matches!(
            outcome,
            CreatePlaylistOutcome::ResponseUnreadable(_)
        ));
        assert_eq!(server.count_method("POST"), 1);
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
        assert_eq!(server.count_matching("/catalog"), 0);
        assert_eq!(server.count_matching("/tracks"), 0);
    }

    #[test]
    fn create_playlist_definitive_http_errors_survive_truncated_bodies() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Mix","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let fallback = FakeAmp::start_raw(move |method, path, seq| {
            if method == "POST" && path == "/v1/me/library/playlists" && seq == 0 {
                Some(truncated_response(400, "{}"))
            } else if method == "POST" && path == "/v1/me/library/playlists" {
                Some(raw_response(201, &created, created.len()))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                Some(raw_response(200, r#"{"data":[]}"#, 11))
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                Some(raw_response(204, "", 0))
            } else {
                Some(raw_response(404, "{}", 2))
            }
        });
        let client = test_client(&fallback.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        let outcome = client
            .create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track))
            .unwrap();
        let CreatePlaylistOutcome::Complete(playlist) = outcome else {
            panic!("expected complete fallback create");
        };
        assert_eq!(playlist.id, "p.new");
        assert_eq!(fallback.count_matching("/v1/me/library/playlists"), 4);

        let failed = FakeAmp::start_raw(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                Some(truncated_response(500, "{}"))
            } else {
                Some(raw_response(204, "", 0))
            }
        });
        let client = test_client(&failed.base, "us");
        let err = client
            .create_library_playlist_outcome("Mix", None, std::slice::from_ref(&track))
            .unwrap_err();
        assert!(matches!(err, lyra_core::Error::Network(ref msg) if msg == "HTTP 500"));
        assert_eq!(failed.count_method("POST"), 1);
        assert_eq!(failed.count_matching("/catalog"), 0);
        assert_eq!(failed.count_matching("/tracks"), 0);

        let expired = FakeAmp::start_raw(|_, _, _| Some(truncated_response(401, "{}")));
        let client = test_client(&expired.base, "us");
        assert!(matches!(
            client.create_library_playlist_outcome("Mix", None, &[]),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert_eq!(expired.count_method("POST"), 1);
    }

    #[test]
    fn other_mutations_keep_errors_for_truncated_2xx_without_replay() {
        let server = FakeAmp::start_raw(|method, _, _| match method {
            "POST" | "PUT" | "DELETE" => Some(truncated_response(200, r#"{"ok":true"#)),
            _ => Some(raw_response(404, "{}", 2)),
        });
        let client = test_client(&server.base, "us");
        let track = Track {
            id: "101".into(),
            title: "Halo".into(),
            ..Track::default()
        };
        assert!(matches!(
            client.add_playlist_tracks("p.1", std::slice::from_ref(&track)),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(server.count_matching("/playlists/p.1/tracks"), 1);
        assert!(matches!(
            client.link_library_playlist_catalog("p.1"),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(server.count_matching("/playlists/p.1/catalog"), 1);
        let reference = lyra_core::PlaylistTrackRef {
            id: "101".into(),
            kind: lyra_core::PlaylistTrackKind::Song,
        };
        assert!(matches!(
            client.replace_library_playlist_tracks("p.1", std::slice::from_ref(&reference)),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(server.count_method("PUT"), 1);
        assert!(matches!(
            client.delete_library_playlist("p.1"),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(server.count_method("DELETE"), 1);
    }

    #[test]
    fn link_playlist_catalog_uses_authorized_exact_route_and_ignores_missing() {
        let server = FakeAmp::start(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists/p.a%2Fb/catalog" {
                Some((202, String::new()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        client.link_library_playlist_catalog("p.a/b").unwrap();
        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].0, "POST");
        assert_eq!(paths[0].1, "/v1/me/library/playlists/p.a%2Fb/catalog");
        assert_eq!(server.request_bodies()[0], "{}");
        assert!(matches!(
            client.link_library_playlist_catalog("  "),
            Err(lyra_core::Error::NotFound)
        ));
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            signed_out.link_library_playlist_catalog("p.a"),
            Err(lyra_core::Error::Unauthorized)
        ));
    }

    #[test]
    fn library_pins_follow_pages_and_keep_playlist_and_song_identity() {
        let first = serde_json::json!({
            "data": [
                {"id":"p.b","type":"library-playlists","meta":{"libraryPin":{"positionUUID":"UUID-B"}}},
                {"id":"i.song1","type":"library-songs","meta":{"libraryPin":{"positionUUID":"UUID-S1"}}},
                {"id":"p.a","type":"library-playlists"}
            ],
            "next": "/v1/me/library/pins?offset=3"
        })
        .to_string();
        let second = serde_json::json!({
            "data": [
                {"id":"i.song2","type":"library-songs"},
                {"id":"p.b","type":"library-playlists","meta":{"libraryPin":{"positionUUID":"DUP"}}},
                {"id":"p.other","type":"library-unknown"}
            ]
        })
        .to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET"
                && path.starts_with("/v1/me/library/pins?")
                && !path.contains("offset=")
            {
                Some((200, first.clone()))
            } else if method == "GET" && path.contains("/v1/me/library/pins?offset=3") {
                Some((200, second.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let pins = client.library_pins().unwrap();
        assert_eq!(
            pins,
            vec![
                lyra_core::LibraryPin::new(
                    "p.b",
                    lyra_core::LibraryPinKind::Playlist,
                    Some("UUID-B".into())
                ),
                lyra_core::LibraryPin::new(
                    "i.song1",
                    lyra_core::LibraryPinKind::Song,
                    Some("UUID-S1".into())
                ),
                lyra_core::LibraryPin::new("p.a", lyra_core::LibraryPinKind::Playlist, None),
                lyra_core::LibraryPin::new("i.song2", lyra_core::LibraryPinKind::Song, None),
                lyra_core::LibraryPin::new("p.other", lyra_core::LibraryPinKind::Playlist, None),
            ]
        );
        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].1.contains("meta=libraryPin"), "{:?}", paths[0]);
        assert!(paths[1].1.contains("offset=3"), "{:?}", paths[1]);
        assert!(
            paths[1].1.contains("meta=libraryPin"),
            "query carried to next page"
        );

        // A failed later page rejects the whole snapshot and an empty/malformed page fails.
        let first_bad = serde_json::json!({
            "data": [{"id":"p.a","type":"library-playlists"}],
            "next": "/v1/me/library/pins?offset=3"
        })
        .to_string();
        let incomplete = FakeAmp::start(move |method, path, _| {
            if method == "GET" && path.contains("offset=3") {
                Some((500, "{}".into()))
            } else if method == "GET" {
                Some((200, first_bad.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&incomplete.base, "us");
        assert!(matches!(
            client.library_pins(),
            Err(lyra_core::Error::Incomplete)
        ));
        let malformed = FakeAmp::start(|_, _, _| Some((200, r#"{"data":"nope"}"#.into())));
        let client = test_client(&malformed.base, "us");
        assert!(matches!(
            client.library_pins(),
            Err(lyra_core::Error::Incomplete)
        ));
    }

    #[test]
    fn library_pin_writes_use_exact_rest_paths_bodies_and_accept_202() {
        let server = FakeAmp::start(|method, path, _| {
            if path.starts_with("/v1/me/library/pins/") {
                if method == "DELETE" && path.ends_with("/missing") {
                    Some((404, "{}".into()))
                } else if method == "POST" || method == "DELETE" {
                    Some((202, String::new()))
                } else {
                    Some((405, "{}".into()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        client.set_playlist_pinned("p.one", true).unwrap();
        client.set_playlist_pinned("p.one", false).unwrap();
        client.move_playlist_pin("p.one", "top").unwrap();
        client.move_playlist_pin("p.one", "UUID-B").unwrap();
        client.set_song_pinned("i.song", true).unwrap();
        client.set_song_pinned("i.song", false).unwrap();
        // Removing an already-absent pin is idempotent.
        client.set_song_pinned("i.missing", false).unwrap();

        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 7);
        assert_eq!(
            paths
                .iter()
                .map(|(m, p)| (m.as_str(), p.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("POST", "/v1/me/library/pins/p.one"),
                ("DELETE", "/v1/me/library/pins/p.one"),
                ("POST", "/v1/me/library/pins/p.one?after=top"),
                ("POST", "/v1/me/library/pins/p.one?after=UUID-B"),
                ("POST", "/v1/me/library/pins/i.song"),
                ("DELETE", "/v1/me/library/pins/i.song"),
                ("DELETE", "/v1/me/library/pins/i.missing"),
            ]
        );
        for (index, body) in server.request_bodies().into_iter().enumerate() {
            if paths[index].0 == "POST" {
                assert_eq!(body, "{}", "POST body at {index}");
            } else {
                assert!(body.is_empty(), "DELETE body at {index}");
            }
        }
        // Non-library songs/playlists are rejected before any request.
        let before = server.total_requests();
        assert!(matches!(
            client.set_song_pinned("123", true),
            Err(lyra_core::Error::NotFound)
        ));
        assert!(matches!(
            client.set_playlist_pinned("i.song", true),
            Err(lyra_core::Error::NotFound)
        ));
        assert_eq!(server.total_requests(), before);
    }

    #[test]
    fn library_pin_writes_are_not_replayed_and_leave_202_to_refresh() {
        let server = FakeAmp::start(move |method, path, _| {
            if method == "POST" && path == "/v1/me/library/pins/p.one" {
                Some((202, String::new()))
            } else if method == "GET" && path.starts_with("/v1/me/library/pins?") {
                Some((200, serde_json::json!({"data": []}).to_string()))
            } else if method == "DELETE" {
                Some((500, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        client.set_playlist_pinned("p.one", true).unwrap();
        assert_eq!(server.count_method("POST"), 1);
        assert_eq!(server.count_matching("/v1/me/library/pins?"), 0);
        // The catalog reports 202 as success; the app must refresh separately to confirm.
        let pins = client.library_pins().unwrap();
        assert!(pins.is_empty());

        assert!(matches!(
            client.set_song_pinned("i.song", false),
            Err(lyra_core::Error::Network(_))
        ));
        assert_eq!(server.count_method("DELETE"), 1);

        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            crate::pins::set_playlist_pinned(&signed_out, "p.one", true),
            Err(lyra_core::Error::Unauthorized)
        ));
    }

    #[test]
    fn playlist_folders_follow_nested_pages_empty_folders_and_cycle_guards() {
        let root = serde_json::json!({
            "data": [
                {"id":"p.loose","type":"library-playlists"},
                {"id":"p.rock","type":"library-playlist-folders","attributes":{"name":"Rock"}},
                {"id":"p.rock2","type":"library-playlist-folders","attributes":{"name":"Rock"}}
            ]
        })
        .to_string();
        let rock = serde_json::json!({
            "data": [
                {"id":"p.a","type":"library-playlists"},
                {"id":"p.old","type":"library-playlist-folders","attributes":{"name":"Old"}}
            ],
            "next": "/v1/me/library/playlist-folders/p.rock/children?offset=2"
        })
        .to_string();
        let rock_more = serde_json::json!({
            "data": [{"id":"p.b","type":"library-playlists"}]
        })
        .to_string();
        let dup = serde_json::json!({
            "data": [{"id":"p.c","type":"library-playlists"}]
        })
        .to_string();
        let old = serde_json::json!({
            "data": [
                {"id":"p.deep","type":"library-playlist-folders","attributes":{"name":"Deep"}},
                {"id":"p.rock","type":"library-playlist-folders","attributes":{"name":"Cycle"}}
            ]
        })
        .to_string();
        let deep = serde_json::json!({
            "data": [{"id":"p.d","type":"library-playlists"}]
        })
        .to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET"
                && path.starts_with("/v1/me/library/playlist-folders/p.playlistsroot/children?")
            {
                Some((200, root.clone()))
            } else if path == "/v1/me/library/playlist-folders/p.rock/children?limit=100" {
                Some((200, rock.clone()))
            } else if path.contains("p.rock/children?offset=2") {
                Some((200, rock_more.clone()))
            } else if path == "/v1/me/library/playlist-folders/p.rock2/children?limit=100" {
                Some((200, dup.clone()))
            } else if path == "/v1/me/library/playlist-folders/p.old/children?limit=100" {
                Some((200, old.clone()))
            } else if path == "/v1/me/library/playlist-folders/p.deep/children?limit=100" {
                Some((200, deep.clone()))
            } else {
                Some((404, String::new()))
            }
        });
        let client = test_client(&server.base, "us");
        let folders = client.library_playlist_folders().unwrap();
        let ids: Vec<_> = folders.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"p.rock"));
        assert!(
            !ids.contains(&"p.rock2"),
            "same-named sibling copies collapse onto one canonical folder"
        );
        assert!(ids.contains(&"p.old") && ids.contains(&"p.deep"));
        assert_eq!(ids.iter().filter(|id| **id == "p.rock").count(), 1);
        let rock = folders.iter().find(|f| f.id == "p.rock").unwrap();
        assert_eq!(rock.parent, None);
        // Same-named sibling copies merge ({p.rock,p.rock2}), children merge, and playlists
        // keep their exact library IDs.
        assert_eq!(rock.playlists, ["p.a", "p.b", "p.c"]);
        let old = folders.iter().find(|f| f.id == "p.old").unwrap();
        assert_eq!(old.parent.as_deref(), Some("p.rock"));
        let deeep = folders.iter().find(|f| f.id == "p.deep").unwrap();
        assert_eq!(deeep.parent.as_deref(), Some("p.old"));
        assert_eq!(deeep.playlists, ["p.d"]);
        let paths = server.paths.lock().unwrap().clone();
        assert!(
            paths[0]
                .1
                .starts_with("/v1/me/library/playlist-folders/p.playlistsroot/children?")
        );
        assert!(paths[0].1.contains("limit=100"));
        assert!(
            paths
                .iter()
                .any(|(m, p)| m == "GET" && p.contains("offset=2"))
        );

        // Empty folder (404) is valid, and malformed/partial/loop failures reject the read.
        let empty = FakeAmp::start(|_, _, _| Some((404, String::new())));
        let client = test_client(&empty.base, "us");
        assert!(client.library_playlist_folders().unwrap().is_empty());
        let malformed = FakeAmp::start(|_, _, _| Some((200, r#"{"data":"no"}"#.into())));
        let client = test_client(&malformed.base, "us");
        assert!(matches!(
            client.library_playlist_folders(),
            Err(lyra_core::Error::Incomplete)
        ));
        let partial = FakeAmp::start(move |_, path, _| {
            if path.contains("offset=1") {
                Some((500, "{}".into()))
            } else {
                Some((
                    200,
                    serde_json::json!({
                        "data": [{"id":"p.a","type":"library-playlists"}],
                        "next": "/v1/me/library/playlist-folders/p.playlistsroot/children?offset=1"
                    })
                    .to_string(),
                ))
            }
        });
        let client = test_client(&partial.base, "us");
        assert!(matches!(
            client.library_playlist_folders(),
            Err(lyra_core::Error::Incomplete)
        ));
        let offhost = FakeAmp::start(|_, _, _| {
            Some((
                200,
                serde_json::json!({
                    "data": [],
                    "next": "https://evil.example/next"
                })
                .to_string(),
            ))
        });
        let client = test_client(&offhost.base, "us");
        assert!(matches!(
            client.library_playlist_folders(),
            Err(lyra_core::Error::Incomplete)
        ));
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            signed_out.library_playlist_folders(),
            Err(lyra_core::Error::Unauthorized)
        ));
    }

    #[test]
    fn account_profile_reads_exact_wire_routes_and_keeps_missing_distinct() {
        let account = serde_json::json!({
            "data": [{"id":"me","type":"user","attributes":{
                "displayName":"Private Account Name",
                "name":"Private Account Name",
                "avatarArtwork": {
                    "url":"https://cdn.example/avatar/{w}x{h}{c}.{f}",
                    "width":640,"height":640
                }
            }}],
            "meta": {"subscription": {"active": true, "storefront": "it"}}
        })
        .to_string();
        let social = serde_json::json!({
            "data": [{"attributes": {"name":"  Ada  ", "handle":" adalovelace "}}]
        })
        .to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "GET"
                && path.starts_with("/v1/me/account?")
                && path.contains("meta=subscription")
            {
                Some((200, account.clone()))
            } else if method == "GET" && path == "/v1/me/social/profile" {
                Some((200, social.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let profile = client.account_profile().unwrap();
        assert_eq!(profile.display_name.as_deref(), Some("Ada"));
        assert_eq!(profile.handle.as_deref(), Some("adalovelace"));
        assert_eq!(profile.subscription, lyra_core::AccountSubscription::Active);
        assert_eq!(profile.storefront.as_deref(), Some("it"));
        let avatar = profile.avatar.expect("https avatar");
        assert_eq!(avatar.url(80), "https://cdn.example/avatar/80x80cc.jpg");
        assert_eq!((avatar.width, avatar.height), (640, 640));
        let paths = server.paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].1.starts_with("/v1/me/account?"));
        assert!(paths[0].1.contains("meta=subscription"));
        assert_eq!(paths[1].1, "/v1/me/social/profile");

        // Missing subscription metadata and explicit false are different answers.
        let missing = serde_json::json!({"data": [{"attributes": {}}]}).to_string();
        let missing_server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/account?") {
                Some((200, missing.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&missing_server.base, "us");
        let profile = client.account_profile().unwrap();
        assert_eq!(
            profile.subscription,
            lyra_core::AccountSubscription::Unknown
        );
        assert_eq!(profile.display_name, None);
        assert_eq!(profile.avatar, None);

        let inactive = serde_json::json!({
            "data": [{"attributes": {}}],
            "meta": {"subscription": {"active": false, "storefront": "gb"}}
        })
        .to_string();
        let inactive_server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/account?") {
                Some((200, inactive.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&inactive_server.base, "us");
        let profile = client.account_profile().unwrap();
        assert_eq!(
            profile.subscription,
            lyra_core::AccountSubscription::Inactive
        );
        assert_eq!(profile.storefront.as_deref(), Some("gb"));
    }

    #[test]
    fn account_profile_partial_malformed_failure_and_private_avatar_rules() {
        // Partial: account succeeds, social is absent, https social artwork is the fallback.
        let account = serde_json::json!({"data": [{"attributes": {}}]}).to_string();
        let social = serde_json::json!({
            "data": [{"attributes": {
                "name":"Grace",
                "artwork":{"url":"https://social.example/pic/{w}x{h}.jpg"}
            }}]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/account?") {
                Some((200, account.clone()))
            } else if path == "/v1/me/social/profile" {
                Some((200, social.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let profile = client.account_profile().unwrap();
        assert_eq!(profile.display_name.as_deref(), Some("Grace"));
        assert!(profile.avatar.is_some());

        // Account-only partial with social failure, private account names, and an unusable/http
        // avatar stays honest: private account display names never fill the social display name.
        let partial = serde_json::json!({
            "data": [{"attributes": {
                "displayName": "Private Account Name",
                "name": "Private Account Name",
                "avatarArtwork": {"url":"http://insecure.example/a.jpg"}
            }}]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/account?") {
                Some((200, partial.clone()))
            } else {
                Some((500, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let profile = client.account_profile().unwrap();
        assert_eq!(profile.display_name, None);
        assert_eq!(
            profile.subscription,
            lyra_core::AccountSubscription::Unknown
        );
        assert_eq!(profile.avatar, None);

        // Malformed account JSON shapes fail before touching social/profile.
        let malformed = FakeAmp::start(|_, path, _| {
            if path.starts_with("/v1/me/account?") {
                Some((200, r#"{"data":"oops"}"#.into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&malformed.base, "us");
        assert!(matches!(
            client.account_profile(),
            Err(lyra_core::Error::Other(_))
        ));
        assert_eq!(malformed.count_matching("/v1/me/social/profile"), 0);

        let invalid = FakeAmp::start(|_, path, _| {
            if path.starts_with("/v1/me/account?") {
                Some((200, "{not json".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&invalid.base, "us");
        assert!(client.account_profile().is_err());

        // Server failure and session expiry are exposed, not turned into empty data.
        let failed = FakeAmp::start(|_, _, _| Some((500, "{}".into())));
        let client = test_client(&failed.base, "us");
        assert!(matches!(
            client.account_profile(),
            Err(lyra_core::Error::Network(_))
        ));
        let expired = FakeAmp::start(|_, _, _| Some((401, "{}".into())));
        let client = test_client(&expired.base, "us");
        assert!(matches!(
            client.account_profile(),
            Err(lyra_core::Error::SessionExpired | lyra_core::Error::Unauthorized)
        ));

        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            signed_out.account_profile(),
            Err(lyra_core::Error::Unauthorized)
        ));
    }

    #[test]
    fn favorite_songs_is_known_by_apples_tag_in_any_language() {
        let marked = serde_json::json!({
            "id": "p.06aW3b8", "type": "library-playlists",
            "attributes": {"name": "Lieblingstitel", "tags": ["favorited"]},
        });
        let page = |playlists: serde_json::Value, next: Option<&str>| {
            serde_json::json!({ "data": playlists, "next": next }).to_string()
        };
        let detail = page(serde_json::json!([marked]), None);
        let first = page(
            serde_json::json!([{
                "id": "p.mine", "type": "library-playlists",
                "attributes": {"name": "Favorite Songs", "canEdit": true},
            }]),
            Some("/v1/me/library/playlists?offset=1"),
        );
        let server = FakeAmp::start(move |_, path, _| {
            // Apple leaves the tags out unless they are asked for, on every page.
            if !path.contains("extend%5Blibrary-playlists%5D=tags")
                && !path.contains("extend[library-playlists]=tags")
            {
                return Some((400, "{}".into()));
            }
            Some((
                200,
                if path.contains("offset=1") || path.starts_with("/v1/me/library/playlists/") {
                    detail.clone()
                } else {
                    first.clone()
                },
            ))
        });
        let client = test_client(&server.base, "us");
        let list = client.library_playlists().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            Playlist::find_favorite_songs(&list).map(|p| p.id.as_str()),
            Some("p.06aW3b8")
        );
        let found = client.playlist("p.06aW3b8").unwrap();
        assert!(found.is_favorites && found.is_favorite_songs());
    }

    #[test]
    fn persisted_storefront_language_skips_storefront_request_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storefront-languages.json");
        let _cache = crate::locale::use_test_cache_file(path);
        let (sf_json, genres_json) = (fixture("storefront.json"), fixture("genres.json"));
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/genres") {
                Some((200, genres_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let first = test_client(&server.base, "us");
        first.use_persisted_locale_cache();
        let first_genres = first.genres().unwrap();
        assert_eq!(server.count_matching("/v1/storefronts/us"), 1);
        assert_eq!(server.count_matching("/v1/catalog/us/genres"), 1);

        // A fresh client and empty in-memory cache are a restart reading the same file.
        crate::locale::clear_memory();
        server.clear_requests();
        let second = test_client(&server.base, "us");
        second.use_persisted_locale_cache();
        assert_eq!(second.genres().unwrap(), first_genres);
        assert_eq!(
            server.count_matching("/v1/storefronts/"),
            0,
            "persisted language must avoid the storefront round-trip"
        );
        assert_eq!(server.total_requests(), 1);

        // A different storefront must not reuse the first storefront's cached language.
        server.clear_requests();
        let other = test_client(&server.base, "gb");
        other.use_persisted_locale_cache();
        let _ = other.genres().unwrap();
        assert_eq!(server.count_matching("/v1/storefronts/gb"), 1);
    }

    #[test]
    fn unconfirmed_storefront_language_is_not_persisted_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storefront-languages.json");
        let _cache = crate::locale::use_test_cache_file(path.clone());
        let sf_json = fixture("storefront.json");
        let sf_for_server = sf_json.clone();
        let failing = Arc::new(AtomicBool::new(true));
        let metadata_missing = Arc::new(AtomicBool::new(false));
        let failing_bg = Arc::clone(&failing);
        let metadata_missing_bg = Arc::clone(&metadata_missing);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                if failing_bg.load(Ordering::SeqCst) {
                    Some((500, "{}".into()))
                } else if metadata_missing_bg.load(Ordering::SeqCst) {
                    Some((200, r#"{"data":[{"id":"us","attributes":{}}]}"#.into()))
                } else {
                    Some((200, sf_for_server.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        forbid_retries_on_this_thread();

        let failed = test_client(&server.base, "us");
        failed.use_persisted_locale_cache();
        let _ = failed.locale_tag().unwrap();
        assert_eq!(server.count_matching("/v1/storefronts/us"), 1);
        assert_eq!(
            crate::locale::cached_storefront_language("us"),
            None,
            "a transient storefront failure must not be persisted"
        );

        crate::locale::clear_memory();
        server.clear_requests();
        failing.store(false, Ordering::SeqCst);
        metadata_missing.store(true, Ordering::SeqCst);
        let bare = test_client(&server.base, "us");
        bare.use_persisted_locale_cache();
        let _ = bare.locale_tag().unwrap();
        assert_eq!(server.count_matching("/v1/storefronts/us"), 1);
        assert_eq!(
            crate::locale::cached_storefront_language("us"),
            None,
            "a response without language metadata must not be persisted"
        );

        crate::locale::clear_memory();
        server.clear_requests();
        metadata_missing.store(false, Ordering::SeqCst);
        let resolved = test_client(&server.base, "us");
        resolved.use_persisted_locale_cache();
        let tag = resolved.locale_tag().unwrap();
        assert_eq!(server.count_matching("/v1/storefronts/us"), 1);
        let page: ApiPage<RawStorefront> = serde_json::from_str(&sf_json).unwrap();
        let expected = locale::language_from_storefront(
            locale::system_language_tag(),
            locale::fallback_language("us"),
            page.data.first(),
        );
        assert_eq!(tag, expected);
        assert_eq!(
            crate::locale::cached_storefront_language("us").as_deref(),
            Some(tag.as_str())
        );

        // The confirmed language is persisted, so the next restart skips the lookup.
        crate::locale::clear_memory();
        server.clear_requests();
        let restarted = test_client(&server.base, "us");
        restarted.use_persisted_locale_cache();
        assert_eq!(restarted.locale_tag().unwrap(), tag);
        assert_eq!(server.count_matching("/v1/storefronts/"), 0);
    }

    #[test]
    fn account_storefront_caches_language_and_skips_second_storefront_request() {
        let (sf_json, genres_json) = (fixture("storefront.json"), fixture("genres.json"));
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/storefront") {
                Some((200, sf_json.clone()))
            } else if path.contains("/genres") {
                Some((200, genres_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "");
        let genres = client.genres().unwrap();
        assert_eq!(genres.len(), 3);
        assert_eq!(server.count_matching("/v1/me/storefront"), 1);
        assert_eq!(server.count_matching("/v1/storefronts/"), 0);
        assert_eq!(server.count_matching("/v1/catalog/in/genres"), 1);
        assert_eq!(client.genres().unwrap(), genres);
        assert_eq!(server.total_requests(), 2);
    }

    #[test]
    fn browse_runs_in_parallel_and_genre_detail_reuses_cached_genre() {
        let (sf_json, genres_json, charts_json) = (
            fixture("storefront.json"),
            fixture("genres.json"),
            fixture("charts_genre.json"),
        );
        // The storefront comes first, then the genres and charts together.
        let overlap = Overlap::new(&[1, 3, 3]);
        let server = FakeAmp::start(move |_, path, seq| {
            if !overlap.reached(seq) {
                return Some((500, "{}".into()));
            }
            if path.starts_with("/v1/storefronts/") {
                return Some((200, sf_json.clone()));
            }
            if path.contains("/charts") {
                Some((200, charts_json.clone()))
            } else if path.contains("/genres") {
                Some((200, genres_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let home = client.browse().unwrap();
        assert_eq!(home.genres.len(), 3);
        assert!(!home.charts.is_empty());
        assert_eq!(server.total_requests(), 2);

        server.clear_requests();
        let pop = client.genre("14").unwrap();
        assert_eq!(pop.genre.name, "Pop");
        assert_eq!(server.count_matching("/genres/14"), 0);
        assert_eq!(server.count_matching("/charts"), 1);
        assert_eq!(server.total_requests(), 1);
    }

    #[test]
    fn catalog_requests_keep_song_play_params() {
        let server = FakeAmp::start(|_, path, _| {
            let name = match path.split('?').next()? {
                "/v1/storefronts/us" => "storefront.json",
                "/v1/catalog/us/artists/5468295" => "artist_views.json",
                "/v1/catalog/us/albums/697194953" => "album_views.json",
                "/v1/catalog/us/search" => "search.json",
                "/v1/catalog/us/charts" => "charts_genre.json",
                _ => return Some((404, "{}".into())),
            };
            Some((200, fixture(name)))
        });
        let client = test_client(&server.base, "us");
        assert!(client.artist("5468295").unwrap().top_songs[0].playable());
        assert!(client.album("697194953").unwrap().tracks[0].playable());
        assert!(client.search("Discovery").unwrap().songs[0].playable());
        client.charts_home().unwrap();

        for (_, path) in server.paths.lock().unwrap().iter() {
            let Some((_, query)) = path.split_once('?') else {
                continue;
            };
            for field in query.split('&') {
                if let Some(fields) = field
                    .strip_prefix("fields[songs]=")
                    .or_else(|| field.strip_prefix("fields%5Bsongs%5D="))
                {
                    assert!(
                        fields
                            .replace("%2C", ",")
                            .split(',')
                            .any(|f| f == "playParams"),
                        "{path}"
                    );
                }
            }
        }
    }

    #[test]
    fn motion_cover_requests_square_editorial_video_for_songs_and_accepts_missing_art() {
        let server = FakeAmp::start(|_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                return Some((200, fixture("storefront.json")));
            }
            let body = if path.starts_with("/v1/catalog/us/songs/123/albums?")
                && path.contains("extend=editorialVideo")
            {
                r#"{"data":[{"attributes":{"editorialVideo":{"motionSquareVideo1x1":{"video":"https://mvod.itunes.apple.com/cover.m3u8"}}}}]}"#
            } else {
                r#"{"data":[{"attributes":{}}]}"#
            };
            Some((200, body.into()))
        });
        let client = test_client(&server.base, "us");
        let cover = client
            .motion_cover(&MotionTarget::Song("123".into()))
            .unwrap()
            .expect("motion cover");
        assert_eq!(cover.master, "https://mvod.itunes.apple.com/cover.m3u8");
        assert_eq!(
            client
                .motion_cover(&MotionTarget::Song("456".into()))
                .unwrap(),
            None
        );
    }

    #[test]
    fn motion_cover_reads_artist_and_playlist_editorial_video_metadata() {
        let server = FakeAmp::start(|_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                return Some((200, fixture("storefront.json")));
            }
            assert!(
                path.contains("extend=editorialVideo"),
                "missing editorialVideo extension: {path}"
            );
            let body = if path.starts_with("/v1/catalog/us/artists/5468295?") {
                r#"{"data":[{"id":"5468295","type":"artists","attributes":{"name":"Artist","editorialVideo":{"motionArtistSquare1x1":{"video":"https://mvod.itunes.apple.com/artist.m3u8"}}}}]}"#
            } else if path.starts_with("/v1/catalog/us/playlists/pl.abc?") {
                r#"{"data":[{"id":"pl.abc","type":"playlists","attributes":{"name":"Mix","editorialVideo":{"motionDetailSquare":{"video":"https://mvod.itunes.apple.com/playlist.m3u8"}}}}]}"#
            } else {
                r#"{"data":[{"id":"0","type":"artists","attributes":{"name":"Still"}}]}"#
            };
            Some((200, body.into()))
        });
        let client = test_client(&server.base, "us");
        assert_eq!(
            client
                .motion_cover(&MotionTarget::Artist("5468295".into()))
                .unwrap()
                .map(|cover| cover.master),
            Some("https://mvod.itunes.apple.com/artist.m3u8".into())
        );
        assert_eq!(
            client
                .motion_cover(&MotionTarget::Playlist("pl.abc".into()))
                .unwrap()
                .map(|cover| cover.master),
            Some("https://mvod.itunes.apple.com/playlist.m3u8".into())
        );
        assert_eq!(
            client
                .motion_cover(&MotionTarget::Artist("77".into()))
                .unwrap(),
            None
        );
        // Library-scoped IDs never make a catalog motion request.
        assert_eq!(
            client
                .motion_cover(&MotionTarget::Artist("r.123".into()))
                .unwrap(),
            None
        );
        assert_eq!(
            client
                .motion_cover(&MotionTarget::Playlist("p.123".into()))
                .unwrap(),
            None
        );
    }

    #[test]
    fn artist_retries_only_the_failed_page_and_caches_final_shelves() {
        let album = |id: &str, artist: &str| {
            serde_json::json!({
                "id": id, "type": "albums",
                "attributes": {"name": id, "artistName": artist}
            })
        };
        let other = album("shared", "Someone Else");
        let artist = serde_json::json!({
            "data": [{
                "id": "5468295", "type": "artists", "attributes": {"name": "Daft Punk"},
                "relationships": {"albums": {
                    "data": [other],
                    "next": "/v1/catalog/us/artists/5468295/albums?offset=100"
                }},
                "views": {
                    "full-albums": {"data": [other]},
                    "appears-on-albums": {"data": [other]}
                }
            }]
        });
        let earlier_page = serde_json::json!({
            "data": [album("first", "Daft Punk")],
            "next": "/v1/catalog/us/artists/5468295/albums?offset=101"
        });
        let later_page = serde_json::json!({"data": [album("last", "Daft Punk")]});
        let attempts = AtomicUsize::new(0);
        let server = FakeAmp::start(move |_, path, _| {
            Some(if path.starts_with("/v1/storefronts/") {
                (200, fixture("storefront.json"))
            } else if path.contains("offset=100") {
                (200, earlier_page.to_string())
            } else if path.contains("offset=101") {
                if attempts.fetch_add(1, Ordering::SeqCst) < 3 {
                    (429, "{}".into())
                } else {
                    (200, later_page.to_string())
                }
            } else if path.contains("/artists/5468295") {
                (200, artist.to_string())
            } else if path.contains("/albums/697194953") {
                (200, fixture("album_views.json"))
            } else {
                (404, "{}".into())
            })
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let start = Instant::now();
        assert!(
            matches!(client.artist("5468295"), Err(lyra_core::Error::Network(msg)) if msg.contains("429"))
        );
        assert!(start.elapsed() >= Duration::from_millis(300));
        assert_eq!(server.total_requests(), 5);
        assert_eq!(server.count_matching("offset=100"), 1);
        assert_eq!(server.count_matching("offset=101"), 3);
        assert!(client.cached_artist_context("us", "5468295").is_none());

        let full = client.artist("5468295").unwrap();
        assert_eq!(
            full.albums
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "last"]
        );
        assert_eq!(full.appears_on[0].id, "shared");
        server.clear_requests();
        let album = client.album("697194953").unwrap();
        assert!(album.more_by.iter().any(|a| a.id == "last"));
        assert_eq!(server.total_requests(), 1);
    }

    #[test]
    fn full_artist_page_also_falls_back_without_in_favorites() {
        let artist = fixture("artist_views.json");
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, fixture("storefront.json")))
            } else if path.contains("/artists/5468295") {
                if path.contains("inFavorites") {
                    Some((400, "{}".into()))
                } else {
                    Some((200, artist.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let artist = client.artist("5468295").unwrap();
        assert_eq!(artist.favorite, FavoriteState::Unknown);
        assert_eq!(server.count_matching("/artists/5468295"), 2);
    }

    #[test]
    fn artist_favorite_extension_is_requested_only_for_signed_in_accounts() {
        let mut artist: serde_json::Value =
            serde_json::from_str(&fixture("artist_views.json")).unwrap();
        artist["data"][0]["attributes"]["inFavorites"] = serde_json::json!(true);
        let artist = artist.to_string();
        let server = FakeAmp::start(move |_, path, _| {
            Some(if path.starts_with("/v1/storefronts/") {
                (200, fixture("storefront.json"))
            } else if path.contains("/artists/5468295") {
                (200, artist.clone())
            } else {
                (404, "{}".into())
            })
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        let signed_in = client.artist_summary("5468295").unwrap().unwrap();
        assert_eq!(signed_in.favorite, FavoriteState::Favorite);
        let (_, path) = server.paths.lock().unwrap()[0].clone();
        assert!(path.contains("inFavorites"), "{path}");

        let creds = Credentials {
            media_user_token: String::new(),
            ..client.credentials()
        };
        client.set_credentials(creds);
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        let signed_out = client.artist_summary("5468295").unwrap().unwrap();
        assert_eq!(signed_out.favorite, FavoriteState::Unknown);
        let (_, path) = server.paths.lock().unwrap()[0].clone();
        assert!(!path.contains("inFavorites"), "{path}");
    }

    #[test]
    fn a_signed_in_artist_request_falls_back_when_in_favorites_is_rejected() {
        let artist = fixture("artist_views.json");
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, fixture("storefront.json")))
            } else if path.contains("/artists/5468295") {
                if path.contains("inFavorites") {
                    Some((400, "{}".into()))
                } else {
                    Some((200, artist.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let artist = client.artist_summary("5468295").unwrap().expect("artist");
        assert_eq!(artist.favorite, FavoriteState::Unknown);
        assert_eq!(server.count_matching("/artists/5468295"), 2);
    }

    #[test]
    fn library_artist_list_skips_catalog_favorite_requests_and_detail_hydrates() {
        const ARTIST_COUNT: usize = 25;
        let rows = (0..ARTIST_COUNT)
            .map(|i| {
                serde_json::json!({
                    "id": format!("r.artist.{i}"),
                    "type": "library-artists",
                    "attributes": {"name": format!("Artist {i}")},
                    "relationships": {"catalog": {"data": [{
                        "id": format!("c.artist.{i}"),
                        "type": "artists",
                        "attributes": {"name": format!("Artist {i}")}
                    }]}}
                })
            })
            .collect::<Vec<_>>();
        let single = serde_json::json!({"data": [rows[0].clone()]}).to_string();
        let list = serde_json::json!({"data": rows}).to_string();
        let catalog = serde_json::json!({"data": [{
            "id": "c.artist.0",
            "type": "artists",
            "attributes": {"name": "Artist 0", "inFavorites": true}
        }]})
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, fixture("storefront.json")))
            } else if path.starts_with("/v1/me/library/artists/r.artist.0/albums") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.starts_with("/v1/me/library/artists/r.artist.0") {
                Some((200, single.clone()))
            } else if path.starts_with("/v1/me/library/artists") {
                Some((200, list.clone()))
            } else if path.contains("/v1/catalog/us/artists/c.artist.0")
                && path.contains("inFavorites")
            {
                Some((200, catalog.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let artists = Catalog::library_artists(&client).unwrap();
        assert_eq!(artists.len(), ARTIST_COUNT);
        assert!(
            artists
                .iter()
                .all(|artist| artist.favorite == FavoriteState::Unknown)
        );
        assert_eq!(artists[0].id, "r.artist.0");
        assert_eq!(artists[ARTIST_COUNT - 1].id, "r.artist.24");
        assert_eq!(server.total_requests(), 1);
        assert_eq!(server.count_matching("/v1/catalog/"), 0);
        assert_eq!(server.count_matching("/artists/c."), 0);

        server.clear_requests();
        let detail = Catalog::library_artist(&client, "r.artist.0").unwrap();
        assert_eq!(detail.favorite, FavoriteState::Favorite);
        assert_eq!(server.count_matching("/artists/c.artist.0"), 1);
        assert!(server.paths.lock().unwrap().iter().any(|(_, path)| {
            path.contains("/v1/catalog/us/artists/c.artist.0") && path.contains("inFavorites")
        }));
    }

    #[test]
    fn library_artist_detail_favorite_hydration_failure_keeps_artist_unknown() {
        let lib_row = r#"{"id":"r.noart","type":"library-artists","attributes":{"name":"The Beatles"},"relationships":{"catalog":{"data":[{"id":"136975","type":"artists","attributes":{"name":"The Beatles"}}]}}}"#;
        let list = format!(r#"{{"data":[{lib_row}]}}"#);
        let single = format!(r#"{{"data":[{lib_row}]}}"#);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, fixture("storefront.json")))
            } else if path.starts_with("/v1/me/library/artists/r.noart/albums") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.starts_with("/v1/me/library/artists/r.noart") {
                Some((200, single.clone()))
            } else if path.starts_with("/v1/me/library/artists") {
                Some((200, list.clone()))
            } else if path.contains("/v1/catalog/us/artists/136975") {
                Some((500, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let artists = Catalog::library_artists(&client).unwrap();
        assert_eq!(artists[0].favorite, FavoriteState::Unknown);
        assert_eq!(server.total_requests(), 1);
        assert_eq!(server.count_matching("/v1/catalog/"), 0);

        server.clear_requests();
        let detail = Catalog::library_artist(&client, "r.noart").unwrap();
        assert_eq!(detail.favorite, FavoriteState::Unknown);
        assert_eq!(
            server.count_matching("/artists/136975"),
            MAX_ATTEMPTS as usize,
            "detail hydration should hit the catalog once per bounded GET attempt"
        );
    }

    #[test]
    fn library_artist_overlaps_favorite_hydration_with_albums_after_artist_response() {
        let lib_row = r#"{"id":"r.overlap","type":"library-artists","attributes":{"name":"Overlap"},"relationships":{"catalog":{"data":[{"id":"c.overlap","type":"artists","attributes":{"name":"Overlap"}}]}}}"#;
        let single = format!(r#"{{"data":[{lib_row}]}}"#);
        let catalog = r#"{"data":[{"id":"c.overlap","type":"artists","attributes":{"name":"Overlap","inFavorites":true}}]}"#;
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let overlapped = Arc::new(AtomicBool::new(false));
        let gate_bg = Arc::clone(&gate);
        let overlapped_bg = Arc::clone(&overlapped);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, fixture("storefront.json")))
            } else if path.starts_with("/v1/me/library/artists/r.overlap/albums") {
                let (lock, changed) = &*gate_bg;
                let favorite_started = lock.lock().unwrap();
                let (favorite_started, wait) = changed
                    .wait_timeout_while(favorite_started, Duration::from_secs(2), |started| {
                        !*started
                    })
                    .unwrap();
                overlapped_bg.store(*favorite_started && !wait.timed_out(), Ordering::SeqCst);
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.starts_with("/v1/me/library/artists/r.overlap") {
                Some((200, single.clone()))
            } else if path.contains("/v1/catalog/us/artists/c.overlap") {
                let (lock, changed) = &*gate_bg;
                *lock.lock().unwrap() = true;
                changed.notify_all();
                Some((200, catalog.into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let detail = Catalog::library_artist(&client, "r.overlap").unwrap();
        assert_eq!(detail.favorite, FavoriteState::Favorite);
        assert!(
            overlapped.load(Ordering::SeqCst),
            "favorite hydration must start while albums are still pending"
        );
    }

    #[test]
    fn artist_summary_requests_top_songs_latest_release_and_both_header_images() {
        let mut artist: serde_json::Value =
            serde_json::from_str(&fixture("artist_views.json")).unwrap();
        let resource = artist["data"][0].as_object_mut().unwrap();
        resource.remove("relationships");
        resource["views"]
            .as_object_mut()
            .unwrap()
            .retain(|view, _| matches!(view.as_str(), "top-songs" | "latest-release"));
        let server = FakeAmp::start(move |_, path, _| {
            Some(if path.starts_with("/v1/storefronts/") {
                (200, fixture("storefront.json"))
            } else if path.contains("/artists/5468295") {
                (200, artist.to_string())
            } else {
                (404, "{}".into())
            })
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let summary = client.artist_summary("5468295").unwrap().expect("summary");
        assert!(summary.partial);
        assert_eq!(summary.name, "Daft Punk");
        assert_eq!(summary.top_songs.len(), 2);
        assert!(summary.artwork.is_some());
        assert!(summary.banner.is_some());
        assert!(summary.latest_release.is_some());
        assert!(summary.albums.is_empty());
        assert!(client.cached_artist_context("us", "5468295").is_none());
        assert_eq!(server.total_requests(), 1);
        let (_, path) = server.paths.lock().unwrap()[0].clone();
        assert!(
            !path.contains("include=albums"),
            "summary asked for albums: {path}"
        );
        assert!(
            path.contains("views=top-songs%2Clatest-release") && path.contains("editorialArtwork"),
            "summary missed a view or the artwork extension: {path}"
        );
    }

    #[test]
    fn artist_summary_marks_songs_in_the_library_without_the_full_answer() {
        let base: serde_json::Value = serde_json::from_str(&fixture("artist_views.json")).unwrap();
        let response = |mark_library: bool| {
            let mut artist = base.clone();
            let resource = artist["data"][0].as_object_mut().unwrap();
            resource.remove("relationships");
            resource["views"]
                .as_object_mut()
                .unwrap()
                .retain(|view, _| matches!(view.as_str(), "top-songs" | "latest-release"));
            if mark_library {
                let songs = resource["views"]["top-songs"]["data"]
                    .as_array_mut()
                    .unwrap();
                songs[0]["relationships"] = serde_json::json!({
                    "library": {"data": [{"id": "i.one", "type": "library-songs"}]}
                });
            }
            artist.to_string()
        };
        let with_library = response(true);
        let without_library = response(false);
        let server = FakeAmp::start(move |_, path, _| {
            Some(if path.starts_with("/v1/storefronts/") {
                (200, fixture("storefront.json"))
            } else if path.contains("/artists/5468295") {
                if path.contains("include%5Bsongs%5D=library")
                    || path.contains("include[songs]=library")
                {
                    (200, with_library.clone())
                } else {
                    (200, without_library.clone())
                }
            } else {
                (404, "{}".into())
            })
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let summary = client.artist_summary("5468295").unwrap().expect("summary");
        let (_, path) = server.paths.lock().unwrap()[0].clone();
        assert!(
            path.contains("include%5Bsongs%5D=library") || path.contains("include[songs]=library"),
            "summary did not ask for library membership: {path}"
        );
        assert!(
            summary.top_songs.iter().any(|track| track.in_library),
            "a song already in the library was not marked before the full answer: {path}"
        );
    }

    #[test]
    fn a_replaced_search_does_not_retry_after_429() {
        let cancel = CancelToken::new();
        let handler_cancel = cancel.clone();
        let server = FakeAmp::start(move |_, path, _| {
            Some(if path.starts_with("/v1/storefronts/") {
                (200, fixture("storefront.json"))
            } else if path.contains("/v1/catalog/us/search") {
                handler_cancel.cancel();
                (429, "{}".into())
            } else {
                (404, "{}".into())
            })
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let err = client.search_cancellable("neon", &cancel).unwrap_err();
        assert!(matches!(err, lyra_core::Error::Network(_)));
        assert_eq!(
            server.count_matching("/v1/catalog/us/search"),
            1,
            "the replaced search retried after a 429"
        );
    }

    #[test]
    fn artist_populates_more_by_cache_for_subsequent_album_opens() {
        let (sf_json, artist_json, album_json) = (
            fixture("storefront.json"),
            fixture("artist_views.json"),
            fixture("album_views.json"),
        );
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/artists/5468295") {
                Some((200, artist_json.clone()))
            } else if path.contains("/albums/697194953") {
                Some((200, album_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        assert_eq!(client.artist("5468295").unwrap().id, "5468295");
        assert_eq!(server.count_matching("/artists/5468295"), 1);

        server.clear_requests();
        let album = client.album("697194953").unwrap();
        assert_eq!(album.title, "Discovery");
        assert!(
            album.tracks.iter().all(|t| t.popular),
            "cached artist top-songs should mark popular tracks on album without extra RTT"
        );
        assert_eq!(server.count_matching("/artists/5468295"), 0);
        assert_eq!(server.total_requests(), 1);
    }

    #[test]
    fn direct_album_open_marks_popular_tracks_via_artist_context_without_extra_rtt() {
        let (sf_json, artist_json, album_json) = (
            fixture("storefront.json"),
            fixture("artist_views.json"),
            fixture("album_views.json"),
        );
        let saw_top_songs_view = Arc::new(AtomicBool::new(false));
        let saw_bg = Arc::clone(&saw_top_songs_view);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/artists/5468295") {
                if path.contains("top-songs") {
                    saw_bg.store(true, Ordering::SeqCst);
                }
                Some((200, artist_json.clone()))
            } else if path.contains("/albums/697194953") {
                Some((200, album_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let album = client.album("697194953").unwrap();
        assert!(saw_top_songs_view.load(Ordering::SeqCst));
        assert_eq!(server.count_matching("/albums/697194953"), 1);
        assert_eq!(server.count_matching("/artists/5468295"), 1);
        assert_eq!(server.total_requests(), 2);
        assert!(album.tracks[0].popular);
        assert!(album.tracks[1].popular);
    }

    #[test]
    fn home_and_made_for_you_share_recommendations_cache() {
        let (sf_json, recs_json) = (
            fixture("storefront.json"),
            fixture("recommendations_made_for_you.json"),
        );
        let playlists_json = serde_json::json!({
            "data": [{ "id": "p.replay", "type": "library-playlists", "attributes": { "name": "Replay 2025", "canEdit": false } }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                Some((200, recs_json.clone()))
            } else if path.starts_with("/v1/me/library/playlists") {
                Some((200, playlists_json.clone()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(!client.home().unwrap().is_empty());
        assert_eq!(server.count_matching("/v1/me/recommendations"), 1);

        server.clear_requests();
        let mixes = client.made_for_you().unwrap();
        assert!(mixes.iter().any(|p| p.title == "Favourites Mix"));
        assert!(mixes.iter().any(|p| p.title == "Replay 2025"));
        assert_eq!(server.count_matching("/v1/me/recommendations"), 0);
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
    }

    #[test]
    fn made_for_you_with_loaded_library_skips_the_library_playlist_refetch() {
        let (sf_json, recs_json) = (
            fixture("storefront.json"),
            fixture("recommendations_made_for_you.json"),
        );
        let playlists_json = serde_json::json!({
            "data": [{ "id": "p.replay", "type": "library-playlists", "attributes": { "name": "Replay 2025", "canEdit": false } }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                Some((200, recs_json.clone()))
            } else if path.starts_with("/v1/me/library/playlists") {
                Some((200, playlists_json.clone()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        assert!(!client.home().unwrap().is_empty());
        let loaded_library = Catalog::library_playlists(&client).unwrap();
        server.clear_requests();

        // Before: made_for_you refetches library playlists even when the app already has them.
        let before = client.made_for_you().unwrap();
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
        assert!(before.iter().any(|p| p.title == "Replay 2025"));
        server.clear_requests();

        // After: passing the loaded list avoids the extra library playlist round trip.
        let after = client.made_for_you_with_library(&loaded_library).unwrap();
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 0);
        assert_eq!(server.count_matching("/v1/me/recommendations"), 0);
        assert_eq!(
            after.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
            before.iter().map(|p| p.title.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn radio_runs_requests_in_parallel_and_caches_station_genres() {
        let live_json = r#"{"data":[{"id":"ra.live","type":"stations","attributes":{"name":"AM1","isLive":true,"playParams":{"format":"stream"}}}]}"#;
        let personal_json = r#"{"data":[{"id":"ra.p","type":"stations","attributes":{"name":"My Station","isLive":false,"playParams":{"format":"tracks"}}}]}"#;
        let genres_json = r#"{"data":[{"id":"sg.1","type":"station-genres","attributes":{"name":"Pop"}},{"id":"sg.2","type":"station-genres","attributes":{"name":"Rock"}}]}"#;
        let genre_stations_json = r#"{"data":[{"id":"ra.g","type":"stations","attributes":{"name":"Genre Radio","isLive":false,"playParams":{"format":"tracks"}}}]}"#;
        let overlap = Overlap::new(&[4, 4, 4, 4, 6, 6]);
        let server = FakeAmp::start(move |_, path, seq| {
            if !overlap.reached(seq) {
                return Some((500, "{}".into()));
            }
            if path.contains("apple-music-live-radio") {
                Some((200, live_json.into()))
            } else if path.contains("personal") {
                Some((200, personal_json.into()))
            } else if path.contains("/recent/radio-stations") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.contains("/station-genres/") {
                Some((200, genre_stations_json.into()))
            } else if path.contains("/station-genres") {
                Some((200, genres_json.into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let radio = client.radio().unwrap();
        assert_eq!(radio.live.len(), 1);
        assert!(radio.personal.is_some());
        assert_eq!(radio.genres.len(), 2);
        assert_eq!(radio.genres[0].stations.len(), 1);
        assert_eq!(radio.genres[1].stations.len(), 1);
        assert_eq!(server.total_requests(), 6);

        server.clear_requests();
        assert_eq!(client.radio().unwrap().genres.len(), 2);
        assert_eq!(server.total_requests(), 3);
        assert_eq!(server.count_matching("station-genres"), 0);
    }

    #[test]
    fn post_endpoints_drop_session_on_401() {
        let server = FakeAmp::start(|_, _, _| Some((401, "{}".into())));
        for call in [
            |c: &AppleMusic| c.add_to_library(lyra_core::LibraryAdd::Song, "123"),
            |c: &AppleMusic| c.create_library_playlist("Test", None, &[]).map(|_| ()),
            |c: &AppleMusic| c.station_tracks("ra.1", 0).map(|_| ()),
            |c: &AppleMusic| c.add_favorite_song("123"),
        ] {
            let client = test_client(&server.base, "us");
            assert!(matches!(
                call(&client),
                Err(lyra_core::Error::SessionExpired)
            ));
            assert!(client.credentials().media_user_token.is_empty());
        }
    }

    /// `{"exp":1}`: ran out in 1970.
    const OLD_TOKEN: &str = "eyJhbGciOiJub25lIn0.eyJleHAiOjF9.e30";

    #[test]
    fn a_web_token_that_ran_out_is_replaced_and_the_session_stays() {
        let server = FakeAmp::start(|_, _, _| Some((200, r#"{"data":[]}"#.into())));
        let client = test_client(&server.base, "us");
        client.set_credentials(Credentials {
            developer_token: OLD_TOKEN.into(),
            ..client.credentials()
        });
        *lock(&client.inner.next_token) = Some("next-token".into());
        let told = Arc::<Mutex<Vec<String>>>::default();
        let log = told.clone();
        client.on_token_renewed(move |token| lock(&log).push(token.to_owned()));

        client.add_favorite_song("123").unwrap();
        let creds = client.credentials();
        assert_eq!(creds.developer_token, "next-token");
        assert_eq!(creds.media_user_token, "mut-test");
        assert_eq!(*lock(&told), ["next-token"]);
        assert!(!client.session_ended());
    }

    #[test]
    fn a_refused_web_token_is_replaced_once_before_the_session_ends() {
        for (answers, kept) in [([401, 200], true), ([401, 401], false)] {
            let server = FakeAmp::start(move |_, _, seq| {
                Some((answers[seq.min(1)], r#"{"data":[]}"#.into()))
            });
            let client = test_client(&server.base, "us");
            *lock(&client.inner.next_token) = Some("next-token".into());
            let result = client.add_favorite_song("123");
            assert_eq!(result.is_ok(), kept, "{result:?}");
            assert_eq!(server.total_requests(), 2);
            assert_eq!(client.session_ended(), !kept);
            assert_eq!(client.credentials().media_user_token.is_empty(), !kept);
        }
    }

    #[test]
    fn a_late_401_leaves_the_next_account_signed_in() {
        let client: Arc<Mutex<Option<AppleMusic>>> = Arc::default();
        let shared = Arc::clone(&client);
        // The account changes while Apple answers the first request.
        let server = FakeAmp::start(move |_, _, seq| {
            if seq == 0 {
                let client = shared.lock().unwrap().clone().unwrap();
                let creds = Credentials {
                    media_user_token: "next-account".into(),
                    ..client.credentials()
                };
                client.set_credentials(creds);
            }
            Some((401, "{}".into()))
        });
        let old = test_client(&server.base, "us");
        *client.lock().unwrap() = Some(old.clone());
        let late = old.add_favorite_song("123");
        assert!(matches!(late, Err(lyra_core::Error::Other(_))), "{late:?}");
        assert_eq!(old.credentials().media_user_token, "next-account");

        // A refusal of the account that is signed in still ends it.
        let refused = old.add_favorite_song("123");
        assert!(matches!(refused, Err(lyra_core::Error::SessionExpired)));
        assert!(old.credentials().media_user_token.is_empty());
    }

    #[test]
    fn stalled_response_times_out_and_retries_successfully() {
        let (genres_json, sf_json) = (fixture("genres.json"), fixture("storefront.json"));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                return Some((200, sf_json.clone()));
            }
            if hits_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                thread::sleep(Duration::from_millis(600));
                return None;
            }
            Some((200, genres_json.clone()))
        });
        let client = AppleMusic::with_test_base(
            Credentials {
                developer_token: "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxOTk5OTk5OTk5fQ.sig".into(),
                media_user_token: "mut-test".into(),
                storefront: "us".into(),
            },
            server.base.clone(),
            test_agent(Duration::from_millis(200)),
        );
        assert_eq!(client.genres().unwrap().len(), 3);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn home_requests_listen_now_hydrates_resources_and_keeps_top_picks_first() {
        let sf_json = fixture("storefront.json");
        let listen_now_json = serde_json::json!({
            "data": [
                { "id": "rec-top", "type": "personal-recommendation" },
                { "id": "rec-mfy", "type": "personal-recommendation" }
            ],
            "resources": {
                "personal-recommendation": {
                    "rec-top": {
                        "id": "rec-top", "type": "personal-recommendation",
                        "attributes": { "title": { "stringForDisplay": "Ausgewählt für dich" }, "display": { "kind": "MusicNotesHeroShelf" } },
                        "relationships": { "contents": { "data": [{ "id": "100", "type": "albums" }, { "id": "pl.mix", "type": "playlists" }] } }
                    },
                    "rec-mfy": {
                        "id": "rec-mfy", "type": "personal-recommendation",
                        "attributes": { "title": { "stringForDisplay": "Made for You" } },
                        "relationships": { "contents": { "data": [{ "id": "pl.mix", "type": "playlists" }] } }
                    }
                },
                "albums": { "100": { "id": "100", "type": "albums", "attributes": { "name": "Discovery", "artistName": "Daft Punk" } } },
                "playlists": { "pl.mix": { "id": "pl.mix", "type": "playlists", "attributes": { "name": "Favorites Mix", "curatorName": "Apple Music" } } }
            }
        })
        .to_string();
        let recent_json = serde_json::json!({
            "data": [{ "id": "200", "type": "albums", "attributes": { "name": "Cross", "artistName": "Justice" } }]
        })
        .to_string();
        let seen = Arc::new(AtomicBool::new(false));
        let seen_bg = Arc::clone(&seen);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                if path.contains("name=listen-now") && path.contains("MusicNotesHeroShelf") {
                    seen_bg.store(true, Ordering::SeqCst);
                }
                Some((200, listen_now_json.clone()))
            } else if path.starts_with("/v1/me/recent/played") {
                Some((200, recent_json.clone()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        let shelves = client.home().unwrap();
        assert!(seen.load(Ordering::SeqCst));
        let titles: Vec<_> = shelves.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Ausgewählt für dich", "Recently Played", "Made for You"]
        );
        assert_eq!(shelves[0].items.len(), 2);
    }

    #[test]
    fn home_falls_back_to_plain_recommendations_when_listen_now_fails() {
        let (sf_json, plain_json) = (
            fixture("storefront.json"),
            fixture("recommendations_made_for_you.json"),
        );
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                if path.contains("name=listen-now") {
                    Some((400, "{}".into()))
                } else {
                    Some((200, plain_json.clone()))
                }
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(
            client
                .home()
                .unwrap()
                .iter()
                .any(|s| s.title == "Made for You")
        );
        assert_eq!(server.count_matching("/v1/me/recommendations"), 2);

        let expired_server = FakeAmp::start(|_, path, _| {
            if path.starts_with("/v1/me/recommendations") {
                Some((401, "{}".into()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let expired_client = test_client(&expired_server.base, "us");
        assert!(matches!(
            expired_client.home(),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert_eq!(expired_server.count_matching("/v1/me/recommendations"), 1);
    }

    #[test]
    fn missing_page_query_forwards_only_absent_non_offset_params() {
        let query = [
            ("limit", "100"),
            ("offset", "0"),
            ("include[library-songs]", "catalog,albums"),
            ("fields[library-albums]", "dateAdded"),
            ("sort", "-dateAdded"),
        ];
        let missing = missing_page_query(
            "https://amp-api.music.apple.com/v1/me/library/songs?offset=100",
            &query,
        );
        assert_eq!(
            missing,
            vec![
                ("limit", "100"),
                ("include[library-songs]", "catalog,albums"),
                ("fields[library-albums]", "dateAdded"),
                ("sort", "-dateAdded"),
            ]
        );
        let already = missing_page_query(
            "https://amp-api.music.apple.com/v1/me/library/songs?offset=100&limit=100&include%5Blibrary-songs%5D=catalog%2Calbums&sort=-dateAdded",
            &query,
        );
        assert_eq!(already, vec![("fields[library-albums]", "dateAdded")]);
    }

    #[test]
    fn library_songs_requests_date_added_sort_and_preserves_params_across_pages() {
        let page1 = serde_json::json!({
            "data": [{
                "id": "i.newest",
                "type": "library-songs",
                "attributes": {
                    "name": "Zebra",
                    "artistName": "Artist A",
                    "albumName": "Album New",
                    "playParams": { "id": "i.newest", "catalogId": "9001" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "id": "l.new",
                            "type": "library-albums",
                            "attributes": { "dateAdded": "2026-04-01T12:00:00Z" }
                        }]
                    }
                }
            }],
            "next": "/v1/me/library/songs?offset=100"
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": [{
                "id": "i.oldest",
                "type": "library-songs",
                "attributes": {
                    "name": "Alpha",
                    "artistName": "Artist B",
                    "albumName": "Album Old",
                    "playParams": { "id": "i.oldest", "catalogId": "9002" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "id": "l.old",
                            "type": "library-albums",
                            "attributes": { "dateAdded": "2023-01-15T08:00:00Z" }
                        }]
                    }
                }
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if !path.starts_with("/v1/me/library/songs") {
                return Some((404, "{}".into()));
            }
            if path.contains("offset=100") {
                Some((200, page2.clone()))
            } else {
                Some((200, page1.clone()))
            }
        });
        let client = test_client(&server.base, "us");
        let tracks = client.library_songs(0).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "9001");
        assert_eq!(
            tracks[0].date_added.as_deref(),
            Some("2026-04-01T12:00:00Z")
        );
        assert_eq!(tracks[0].album_id, None);
        assert_eq!(tracks[1].id, "9002");
        assert_eq!(
            tracks[1].date_added.as_deref(),
            Some("2023-01-15T08:00:00Z")
        );
        assert_eq!(tracks[1].album_id, None);

        let recorded: Vec<String> = server
            .paths
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(recorded.len(), 2);
        for req_path in &recorded {
            assert!(req_path.contains("sort=-dateAdded"), "{req_path}");
            assert!(req_path.contains("limit=100"), "{req_path}");
            assert!(
                req_path.contains("include%5Blibrary-songs%5D=catalog%2Calbums")
                    || req_path.contains("include[library-songs]=catalog,albums"),
                "{req_path}"
            );
            assert!(
                req_path.contains("fields%5Blibrary-albums%5D=dateAdded")
                    || req_path.contains("fields[library-albums]=dateAdded"),
                "{req_path}"
            );
        }
        assert!(recorded[0].contains("offset=0"), "{}", recorded[0]);
        assert!(recorded[1].contains("offset=100"), "{}", recorded[1]);
        assert_eq!(
            recorded[1].matches("offset=").count(),
            1,
            "next page must not duplicate offset: {}",
            recorded[1]
        );

        // By the page: each arrives on its own, and refusing one skips the pages after it.
        let mut pages = Vec::new();
        client
            .library_songs_paged(&mut |page| {
                pages.push(page.into_iter().map(|t| t.id).collect::<Vec<_>>());
                true
            })
            .unwrap();
        assert_eq!(pages, [["9001"], ["9002"]]);
        assert_eq!(server.count_matching("/v1/me/library/songs"), 4);
        client.library_songs_paged(&mut |_| false).unwrap();
        assert_eq!(server.count_matching("/v1/me/library/songs"), 5);
    }

    #[test]
    fn a_library_of_more_than_4100_songs_loads_to_the_end() {
        let server = FakeAmp::start(|_, path, _| {
            let offset: usize = path
                .split("offset=")
                .nth(1)?
                .split('&')
                .next()?
                .parse()
                .ok()?;
            let mut page = serde_json::json!({ "data": [{
                "id": format!("i.{offset}"),
                "type": "library-songs",
                "attributes": {
                    "name": "Song",
                    "artistName": "Artist",
                    "playParams": { "id": format!("i.{offset}"), "catalogId": offset.to_string() }
                }
            }] });
            if offset < 4_900 {
                page["next"] = format!("/v1/me/library/songs?offset={}", offset + 100).into();
            }
            Some((200, page.to_string()))
        });
        let client = test_client(&server.base, "us");
        assert_eq!(client.library_songs(0).unwrap().len(), 50);
    }

    #[test]
    fn many_songs_load_in_one_request_per_hundred() {
        let server = FakeAmp::start(|_, path, _| {
            let ids = path
                .split("ids=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap();
            let library = path.starts_with("/v1/me/library/songs");
            let data: Vec<_> = ids
                .replace("%2C", ",")
                .split(',')
                .map(|id| {
                    serde_json::json!({
                        "id": id,
                        "type": if library { "library-songs" } else { "songs" },
                        "attributes": { "name": id, "artistName": "A", "playParams": { "id": id } }
                    })
                })
                .collect();
            Some((200, serde_json::json!({ "data": data }).to_string()))
        });
        let client = test_client(&server.base, "us");
        let mut ids: Vec<String> = (1000..1150).map(|n| n.to_string()).collect();
        ids.push("i.upload".into());
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let songs = client.songs(&ids).unwrap();
        assert_eq!(songs.iter().map(|t| &*t.id).collect::<Vec<_>>(), ids);
        assert_eq!(server.count_matching("/v1/catalog/us/songs?"), 2);
        assert_eq!(server.count_matching("/v1/me/library/songs?"), 1);
    }

    #[test]
    fn library_songs_falls_back_cleanly_on_http_400() {
        let body = serde_json::json!({
            "data": [{
                "id": "i.song1",
                "type": "library-songs",
                "attributes": {
                    "name": "Fallback Track",
                    "artistName": "Artist",
                    "playParams": { "id": "i.song1", "catalogId": "555" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "id": "l.alb",
                            "type": "library-albums",
                            "attributes": { "dateAdded": "2025-07-01T00:00:00Z" }
                        }]
                    }
                }
            }]
        })
        .to_string();

        // Reject sort=-dateAdded with 400 -> falls back to include[library-songs]=catalog,albums
        let body_a = body.clone();
        let server_a = FakeAmp::start(move |_, path, _| {
            if path.contains("sort=-dateAdded") {
                Some((400, "{}".into()))
            } else {
                Some((200, body_a.clone()))
            }
        });
        let client_a = test_client(&server_a.base, "us");
        let tracks_a = client_a.library_songs(0).unwrap();
        assert_eq!(tracks_a.len(), 1);
        assert_eq!(tracks_a[0].id, "555");
        assert_eq!(
            tracks_a[0].date_added.as_deref(),
            Some("2025-07-01T00:00:00Z")
        );
        assert_eq!(server_a.count_matching("/v1/me/library/songs"), 2);

        // Reject typed include too -> falls back to plain include=catalog
        let body_b = body;
        let server_b = FakeAmp::start(move |_, path, _| {
            if path.contains("include=catalog") {
                Some((200, body_b.clone()))
            } else {
                Some((400, "{}".into()))
            }
        });
        let client_b = test_client(&server_b.base, "us");
        let tracks_b = client_b.library_songs(0).unwrap();
        assert_eq!(tracks_b.len(), 1);
        assert_eq!(tracks_b[0].id, "555");
        assert_eq!(server_b.count_matching("/v1/me/library/songs"), 3);

        // 401 SessionExpired must NOT retry fallback queries
        let server_401 = FakeAmp::start(|_, _, _| Some((401, "{}".into())));
        let client_401 = test_client(&server_401.base, "us");
        assert!(matches!(
            client_401.library_songs(0),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert_eq!(server_401.count_matching("/v1/me/library/songs"), 1);
    }

    #[test]
    fn artist_top_songs_fetches_paginated_view_dedupes_populates_artist_id_and_caches() {
        let sf_json = fixture("storefront.json");
        let make_song = |id: &str, title: &str, with_artist_rel: bool| {
            let mut obj = serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": title,
                    "artistName": "Daft Punk",
                    "albumName": "Discovery",
                    "durationInMillis": 210_000,
                    "playParams": { "id": id, "kind": "song" }
                }
            });
            if with_artist_rel {
                obj["relationships"] = serde_json::json!({
                    "artists": { "data": [{ "id": "5468295", "type": "artists" }] }
                });
            }
            obj
        };
        let page1 = serde_json::json!({
            "data": (0..30)
                .map(|i| make_song(&format!("s{i}"), &format!("Song {i}"), i == 0))
                .collect::<Vec<_>>(),
            "next": "/v1/catalog/us/artists/5468295/view/top-songs?offset=30"
        })
        .to_string();
        let mut page2_items = vec![make_song("s0", "Song 0 Duplicate", false)];
        page2_items
            .extend((30..55).map(|i| make_song(&format!("s{i}"), &format!("Song {i}"), false)));
        let page2 = serde_json::json!({
            "data": page2_items,
            "next": "/v1/catalog/us/artists/5468295/view/top-songs?offset=60"
        })
        .to_string();

        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/catalog/us/artists/5468295/view/top-songs") {
                if path.contains("offset=30") {
                    Some((200, page2.clone()))
                } else {
                    Some((200, page1.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let tracks = client.artist_top_songs("5468295").unwrap();
        assert_eq!(tracks.len(), ARTIST_TOP_SONGS_TRACK_LIMIT);
        assert_eq!(tracks[0].id, "s0");
        assert_eq!(tracks[29].id, "s29");
        assert_eq!(tracks[30].id, "s30");
        assert_eq!(tracks[49].id, "s49");
        assert!(
            tracks
                .iter()
                .all(|t| t.artist_id.as_deref() == Some("5468295"))
        );
        assert!(
            tracks
                .iter()
                .all(|t| t.source == Some(lyra_core::PlaySource::Artist) && t.popular)
        );
        // Should stop after page 2 once 50 tracks are collected (never requesting offset=60).
        assert_eq!(server.count_matching("/view/top-songs"), 2);
        let reqs: Vec<String> = server
            .paths
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        assert!(reqs.iter().all(|p| p.contains("limit=30")), "{reqs:?}");
        assert!(!reqs.iter().any(|p| p.contains("offset=60")), "{reqs:?}");

        // Second call hits in-memory cache with zero HTTP requests.
        server.clear_requests();
        let cached = client.artist_top_songs("5468295").unwrap();
        assert_eq!(cached, tracks);
        assert_eq!(server.total_requests(), 0);
    }

    #[test]
    fn artist_top_songs_handles_empty_library_ids_and_errors_gracefully() {
        let sf_json = fixture("storefront.json");
        let fail_first = Arc::new(AtomicBool::new(true));
        let fail_bg = Arc::clone(&fail_first);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/catalog/us/artists/empty-artist/view/top-songs") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.starts_with("/v1/catalog/us/artists/flaky-artist/view/top-songs") {
                if fail_bg.swap(false, Ordering::SeqCst) {
                    Some((500, "{}".into()))
                } else {
                    Some((200, r#"{"data":[]}"#.into()))
                }
            } else if path.starts_with("/v1/catalog/us/artists/expired-artist/view/top-songs") {
                Some((401, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        // Library artist IDs and blank IDs return empty without making HTTP requests.
        assert!(client.artist_top_songs("r.12345").unwrap().is_empty());
        assert!(client.artist_top_songs("   ").unwrap().is_empty());
        assert_eq!(server.total_requests(), 0);

        // Empty data response succeeds and is cached.
        assert!(client.artist_top_songs("empty-artist").unwrap().is_empty());
        assert_eq!(server.count_matching("/empty-artist/view/top-songs"), 1);
        assert!(client.artist_top_songs("empty-artist").unwrap().is_empty());
        assert_eq!(server.count_matching("/empty-artist/view/top-songs"), 1);

        // Error response is surfaced and NOT cached so retry succeeds.
        forbid_retries_on_this_thread();
        assert!(client.artist_top_songs("flaky-artist").is_err());
        assert!(client.artist_top_songs("flaky-artist").unwrap().is_empty());
        assert_eq!(server.count_matching("/flaky-artist/view/top-songs"), 2);

        // 401 drops user session cleanly.
        assert!(matches!(
            client.artist_top_songs("expired-artist"),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert!(client.credentials().media_user_token.is_empty());
    }

    #[test]
    fn artist_top_songs_does_not_cache_partial_results_when_subsequent_page_fails() {
        let sf_json = fixture("storefront.json");
        let make_song = |id: &str, title: &str| {
            serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": title,
                    "artistName": "Daft Punk",
                    "albumName": "Discovery",
                    "durationInMillis": 210_000,
                    "playParams": { "id": id, "kind": "song" }
                }
            })
        };
        let page1 = serde_json::json!({
            "data": (0..30)
                .map(|i| make_song(&format!("p{i}"), &format!("Song {i}")))
                .collect::<Vec<_>>(),
            "next": "/v1/catalog/us/artists/partial-artist/view/top-songs?offset=30"
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": (30..50)
                .map(|i| make_song(&format!("p{i}"), &format!("Song {i}")))
                .collect::<Vec<_>>()
        })
        .to_string();

        let fail_page2 = Arc::new(AtomicBool::new(true));
        let fail_page2_bg = Arc::clone(&fail_page2);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/catalog/us/artists/partial-artist/view/top-songs") {
                if path.contains("offset=30") {
                    if fail_page2_bg.swap(false, Ordering::SeqCst) {
                        Some((500, "{}".into()))
                    } else {
                        Some((200, page2.clone()))
                    }
                } else {
                    Some((200, page1.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        // Page 2 fails -> error is returned and partial page-1 tracks are NOT cached.
        assert!(client.artist_top_songs("partial-artist").is_err());

        // Subsequent call re-fetches both pages and returns all 50 tracks.
        let tracks = client.artist_top_songs("partial-artist").unwrap();
        assert_eq!(tracks.len(), 50);
        assert_eq!(tracks[0].id, "p0");
        assert_eq!(tracks[49].id, "p49");

        // Now that all pages succeeded, the complete list is cached.
        server.clear_requests();
        let cached = client.artist_top_songs("partial-artist").unwrap();
        assert_eq!(cached.len(), 50);
        assert_eq!(server.total_requests(), 0);
    }

    #[test]
    fn lyrics_cache_stores_not_found_negatively_without_caching_transient_errors() {
        let sf_json = fixture("storefront.json");
        let flaky_fail = Arc::new(AtomicBool::new(true));
        let flaky_bg = Arc::clone(&flaky_fail);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/missing-track/") {
                Some((404, "{}".into()))
            } else if path.contains("/songs/half-track/syllable") {
                Some((500, "{}".into()))
            } else if path.contains("/songs/flaky-track/") {
                if flaky_bg.load(Ordering::SeqCst) {
                    Some((500, "{}".into()))
                } else {
                    Some((
                        200,
                        r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Recovered</p>"}}]}"#
                            .into(),
                    ))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        // First lookup tries syllable-lyrics then lyrics -> 404 -> cached negatively.
        assert!(matches!(
            client.lyrics("missing-track"),
            Err(lyra_core::Error::NotFound)
        ));
        assert_eq!(server.count_matching("/songs/missing-track/"), 2);

        // Second lookup hits negative cache with ZERO HTTP requests.
        server.clear_requests();
        assert!(matches!(
            client.lyrics("missing-track"),
            Err(lyra_core::Error::NotFound)
        ));
        assert_eq!(server.total_requests(), 0);

        // One 404 after a failed request does not prove that there are no lyrics.
        for _ in 0..2 {
            server.clear_requests();
            assert!(matches!(
                client.lyrics("half-track"),
                Err(lyra_core::Error::Network(_))
            ));
            assert_eq!(server.count_matching("/songs/half-track/"), 2);
        }

        // Transient 500 error is returned and NOT negatively cached, so retry succeeds & caches.
        assert!(matches!(
            client.lyrics("flaky-track"),
            Err(lyra_core::Error::Network(_))
        ));
        server.clear_requests();
        flaky_fail.store(false, Ordering::SeqCst);
        let recovered = client.lyrics("flaky-track").unwrap();
        assert_eq!(recovered.lines[0].text, "Recovered");
        wait_for_request_count(&server, 2);
        server.clear_requests();
        assert_eq!(
            client.lyrics("flaky-track").unwrap().lines[0].text,
            "Recovered"
        );
        assert_eq!(server.total_requests(), 0);
    }

    #[test]
    fn lyrics_fetches_syllable_and_line_in_parallel_and_prefers_syllable() {
        let sf_json = fixture("storefront.json");
        let gate = Arc::new((Mutex::new(0usize), Condvar::new()));
        let overlapped = Arc::new(AtomicBool::new(false));
        let gate_bg = Arc::clone(&gate);
        let overlapped_bg = Arc::clone(&overlapped);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/parallel-track/") {
                let (lock, ready) = &*gate_bg;
                let mut arrived = lock.lock().unwrap();
                *arrived += 1;
                ready.notify_all();
                if *arrived < 2 {
                    let (arrived, wait) = ready
                        .wait_timeout_while(arrived, Duration::from_secs(1), |n| *n < 2)
                        .unwrap();
                    if !wait.timed_out() && *arrived >= 2 {
                        overlapped_bg.store(true, Ordering::SeqCst);
                    }
                } else {
                    overlapped_bg.store(true, Ordering::SeqCst);
                }
                let body = if path.contains("/syllable-lyrics") {
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Syllable</p>"}}]}"#
                } else {
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Line</p>"}}]}"#
                };
                Some((200, body.into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        let lyrics = client.lyrics("parallel-track").unwrap();
        assert_eq!(lyrics.lines[0].text, "Syllable");
        assert!(
            overlapped.load(Ordering::SeqCst),
            "syllable and line lyric requests must overlap"
        );
        assert_eq!(
            server.count_matching("/songs/parallel-track/syllable-lyrics"),
            1
        );
        assert_eq!(server.count_matching("/songs/parallel-track/lyrics"), 1);
    }

    #[test]
    fn lyrics_returns_syllable_without_waiting_for_a_slow_line_request() {
        let sf_json = fixture("storefront.json");
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let line_arrived = Arc::new(AtomicBool::new(false));
        let release_bg = Arc::clone(&release);
        let arrived_bg = Arc::clone(&line_arrived);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/slow-track/syllable-lyrics") {
                Some((
                    200,
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Syllable</p>"}}]}"#.into(),
                ))
            } else if path.contains("/songs/slow-track/lyrics") {
                arrived_bg.store(true, Ordering::SeqCst);
                let (lock, ready) = &*release_bg;
                let released = lock.lock().unwrap();
                let _ = ready
                    .wait_timeout_while(released, Duration::from_secs(3), |released| !*released)
                    .unwrap();
                Some((
                    200,
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Line</p>"}}]}"#.into(),
                ))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        let started = Instant::now();
        let lyrics = client.lyrics("slow-track").unwrap();
        let elapsed = started.elapsed();
        assert_eq!(lyrics.lines[0].text, "Syllable");
        assert!(
            elapsed < Duration::from_secs(1),
            "syllable lyrics waited {elapsed:?} for the speculative line request"
        );

        let deadline = Instant::now() + Duration::from_secs(1);
        while !line_arrived.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            line_arrived.load(Ordering::SeqCst),
            "the speculative line request should still start"
        );
        let (lock, ready) = &*release;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }

    #[test]
    fn successful_syllable_ignores_a_refused_speculative_line_request() {
        let sf_json = fixture("storefront.json");
        let line_requests = Arc::new(AtomicUsize::new(0));
        let count_bg = Arc::clone(&line_requests);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/refused-line/syllable-lyrics") {
                Some((
                    200,
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Syllable</p>"}}]}"#.into(),
                ))
            } else if path.contains("/songs/refused-line/lyrics") {
                count_bg.fetch_add(1, Ordering::SeqCst);
                Some((401, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        *lock(&client.inner.next_token) = Some("next-token".into());
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        let lyrics = client.lyrics("refused-line").unwrap();
        assert_eq!(lyrics.lines[0].text, "Syllable");
        let deadline = Instant::now() + Duration::from_secs(1);
        while line_requests.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            line_requests.load(Ordering::SeqCst),
            2,
            "the line request should exhaust its 401 retry"
        );
        thread::sleep(Duration::from_millis(100));
        assert!(
            !client.session_ended(),
            "speculative line 401 must not end a session with successful syllable lyrics"
        );
        assert_eq!(client.credentials().media_user_token, "mut-test");
    }

    #[test]
    fn refused_speculative_line_request_expires_session_when_fallback_is_needed() {
        let sf_json = fixture("storefront.json");
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/fallback-refused/syllable-lyrics") {
                Some((404, "{}".into()))
            } else if path.contains("/songs/fallback-refused/lyrics") {
                Some((401, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        *lock(&client.inner.next_token) = Some("next-token".into());
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        assert!(matches!(
            client.lyrics("fallback-refused"),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert!(client.session_ended());
        assert!(client.credentials().media_user_token.is_empty());
        assert_eq!(server.count_matching("/songs/fallback-refused/lyrics"), 2);
    }

    #[test]
    fn lyrics_cache_clears_for_refresh_and_account_credentials() {
        let sf_json = fixture("storefront.json");
        let version = Arc::new(AtomicUsize::new(0));
        let version_bg = Arc::clone(&version);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/cached-track/") {
                let kind = if path.contains("/syllable-lyrics") {
                    "Syllable"
                } else {
                    "Line"
                };
                let text = format!("{kind}{}", version_bg.load(Ordering::SeqCst));
                Some((
                    200,
                    serde_json::json!({
                        "data": [{ "attributes": { "ttml": format!("<p begin='0s'>{text}</p>") } }]
                    })
                    .to_string(),
                ))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        assert_eq!(
            client.lyrics("cached-track").unwrap().lines[0].text,
            "Syllable0"
        );
        wait_for_request_count(&server, 2);
        server.clear_requests();
        assert_eq!(
            client.lyrics("cached-track").unwrap().lines[0].text,
            "Syllable0"
        );
        assert_eq!(server.total_requests(), 0);

        version.store(1, Ordering::SeqCst);
        client.clear_cache();
        server.clear_requests();
        assert_eq!(
            client.lyrics("cached-track").unwrap().lines[0].text,
            "Syllable1"
        );
        wait_for_request_count(&server, 2);

        version.store(2, Ordering::SeqCst);
        let creds = Credentials {
            media_user_token: "mut-other".into(),
            ..client.credentials()
        };
        client.set_credentials(creds);
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        assert_eq!(
            client.lyrics("cached-track").unwrap().lines[0].text,
            "Syllable2"
        );
        wait_for_request_count(&server, 2);
    }

    #[test]
    #[ignore = "deterministic local loopback HTTP latency benchmark"]
    fn bench_album_and_playlist_open_latency() {
        use std::io::{BufRead, BufReader};
        use std::time::Instant;

        const RTT: Duration = Duration::from_millis(150);
        const SLOW_TTFB: Duration = Duration::from_millis(2300);

        struct BenchServer {
            base: String,
            port: u16,
            paths: Arc<Mutex<Vec<String>>>,
            stop: Arc<AtomicBool>,
            join: Option<thread::JoinHandle<()>>,
        }

        impl BenchServer {
            fn start(
                handler: impl Fn(&str) -> (Duration, u16, String) + Send + Sync + 'static,
            ) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                let paths = Arc::new(Mutex::new(Vec::new()));
                let stop = Arc::new(AtomicBool::new(false));
                let handler = Arc::new(handler);
                let (paths_bg, stop_bg) = (Arc::clone(&paths), Arc::clone(&stop));
                let join = thread::spawn(move || {
                    while !stop_bg.load(Ordering::Relaxed) {
                        let Ok((stream, _)) = listener.accept() else {
                            break;
                        };
                        if stop_bg.load(Ordering::Relaxed) {
                            break;
                        }
                        let (handler, paths) = (Arc::clone(&handler), Arc::clone(&paths_bg));
                        thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            let mut writer = stream.try_clone().unwrap();
                            let mut reader = BufReader::new(stream);
                            loop {
                                let mut req_line = String::new();
                                match reader.read_line(&mut req_line) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {}
                                }
                                let target =
                                    req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                                let mut content_len = 0usize;
                                loop {
                                    let mut hdr = String::new();
                                    match reader.read_line(&mut hdr) {
                                        Ok(0) | Err(_) => return,
                                        Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                                        Ok(_) => {
                                            if let Some((k, v)) = hdr.split_once(':')
                                                && k.eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                }
                                if content_len > 0 {
                                    let mut sink = vec![0u8; content_len];
                                    if std::io::Read::read_exact(&mut reader, &mut sink).is_err() {
                                        break;
                                    }
                                }
                                paths.lock().unwrap().push(target.clone());
                                let (delay, status, body) = handler(&target);
                                if !delay.is_zero() {
                                    thread::sleep(delay);
                                }
                                let resp = format!(
                                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                                    body.len()
                                );
                                if writer.write_all(resp.as_bytes()).is_err()
                                    || writer.flush().is_err()
                                {
                                    break;
                                }
                            }
                        });
                    }
                });
                Self {
                    base: format!("http://127.0.0.1:{port}"),
                    port,
                    paths,
                    stop,
                    join: Some(join),
                }
            }

            fn requests(&self) -> Vec<String> {
                self.paths.lock().unwrap().clone()
            }

            fn clear(&self) {
                self.paths.lock().unwrap().clear();
            }
        }

        impl Drop for BenchServer {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                let _ = TcpStream::connect(("127.0.0.1", self.port));
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
            }
        }

        fn bench_agent() -> ureq::Agent {
            let config = ureq::Agent::config_builder()
                .max_idle_connections(32)
                .max_idle_connections_per_host(8)
                .max_idle_age(MAX_IDLE)
                .timeout_resolve(Some(Duration::from_secs(4)))
                .timeout_connect(Some(Duration::from_secs(4)))
                .timeout_send_request(Some(Duration::from_secs(10)))
                .timeout_recv_response(Some(Duration::from_secs(12)))
                .timeout_global(Some(Duration::from_secs(25)))
                .https_only(false)
                .http_status_as_error(false)
                .max_redirects(0)
                .build();
            ureq::Agent::with_parts(
                config,
                net::connector(),
                ureq::unversioned::resolver::DefaultResolver::default(),
            )
        }

        fn make_songs(
            prefix: &str,
            start: usize,
            count: usize,
            library: bool,
        ) -> Vec<serde_json::Value> {
            (start..start + count)
                .map(|i| {
                    let id = if library {
                        format!("i.{prefix}{i}")
                    } else {
                        format!("{}", 10_000 + i)
                    };
                    let mut attrs = serde_json::json!({
                        "name": format!("Track {i}"),
                        "artistName": "Bench Artist",
                        "albumName": "Bench Album",
                        "durationInMillis": 210_000,
                        "trackNumber": i + 1,
                        "discNumber": 1,
                        "composerName": "Bench Composer",
                        "playParams": if library {
                            serde_json::json!({"id": id, "catalogId": format!("{}", 20_000 + i), "kind": "song"})
                        } else {
                            serde_json::json!({"id": id, "kind": "song"})
                        }
                    });
                    if !library {
                        attrs["artwork"] = serde_json::json!({
                            "url": "https://example.invalid/{w}x{h}bb.jpg",
                            "bgColor": "112233"
                        });
                    }
                    serde_json::json!({
                        "id": id,
                        "type": if library { "library-songs" } else { "songs" },
                        "attributes": attrs
                    })
                })
                .collect()
        }

        fn album_payload(
            id: &str,
            artist_id: &str,
            tracks: Vec<serde_json::Value>,
            next: Option<&str>,
        ) -> String {
            let mut tracks_rel = serde_json::json!({ "data": tracks });
            if let Some(n) = next {
                tracks_rel["next"] = serde_json::json!(n);
            }
            serde_json::json!({
                "data": [{
                    "id": id,
                    "type": "albums",
                    "attributes": {
                        "name": format!("Album {id}"),
                        "artistName": "Bench Artist",
                        "genreNames": ["Electronic"],
                        "releaseDate": "2024-01-01",
                        "copyright": "Bench Records",
                        "artwork": {"url": "https://example.invalid/{w}x{h}bb.jpg", "bgColor": "112233"}
                    },
                    "relationships": {
                        "artists": {"data": [{"id": artist_id, "type": "artists"}]},
                        "tracks": tracks_rel
                    },
                    "views": {
                        "related-albums": {"data": [{"id": "rel-1", "type": "albums", "attributes": {"name": "Related", "artistName": "Other"}}]},
                        "other-versions": {"data": [{"id": "alt-1", "type": "albums", "attributes": {"name": "Deluxe", "artistName": "Bench Artist"}}]}
                    }
                }]
            }).to_string()
        }

        let sf_json = fixture("storefront.json");
        let std_album = album_payload("alb-std", "art-std", make_songs("s", 0, 15, false), None);
        let large_album_p1 = album_payload(
            "alb-large",
            "art-large",
            make_songs("lg", 0, 100, false),
            Some("/v1/catalog/us/albums/alb-large/tracks?offset=100"),
        );
        let large_album_p2 = serde_json::json!({
            "data": make_songs("lg", 100, 20, false)
        })
        .to_string();
        let lib_album = serde_json::json!({
            "data": [{
                "id": "l.bench",
                "type": "library-albums",
                "attributes": {
                    "name": "Library Album",
                    "artistName": "Bench Artist",
                    "dateAdded": "2025-01-01T00:00:00Z"
                },
                "relationships": {
                    "catalog": {"data": [{"id": "alb-lib-cat", "type": "albums"}]},
                    "tracks": {"data": make_songs("la", 0, 12, true)}
                }
            }]
        })
        .to_string();
        let lib_cat_album = album_payload(
            "alb-lib-cat",
            "art-lib",
            make_songs("lc", 0, 12, false),
            None,
        );
        let slow_album =
            album_payload("alb-slow", "art-slow", make_songs("sl", 0, 10, false), None);
        let artist_ctx = serde_json::json!({
            "data": [{
                "id": "art-bench",
                "type": "artists",
                "attributes": {"name": "Bench Artist"},
                "relationships": {
                    "albums": {"data": [{"id": "more-1", "type": "albums", "attributes": {"name": "More Album", "artistName": "Bench Artist"}}]}
                },
                "views": {
                    "top-songs": {"data": [{"id": "10000", "type": "songs", "attributes": {"name": "Track 0", "artistName": "Bench Artist", "playParams": {"id": "10000", "kind": "song"}}}]}
                }
            }]
        })
        .to_string();

        // 1,000-track catalog & library playlists (10 pages x 100 tracks)
        let cat_pl_pages: Vec<String> = (0..10)
            .map(|p| {
                let next = (p + 1 < 10).then(|| {
                    format!(
                        "/v1/catalog/us/playlists/pl.bench/tracks?offset={}",
                        (p + 1) * 100
                    )
                });
                if p == 0 {
                    let mut tr = serde_json::json!({"data": make_songs("cp", 0, 100, false)});
                    if let Some(n) = next {
                        tr["next"] = serde_json::json!(n);
                    }
                    serde_json::json!({
                        "data": [{
                            "id": "pl.bench",
                            "type": "playlists",
                            "attributes": {"name": "Catalog 1000", "curatorName": "Apple Music"},
                            "relationships": {"tracks": tr}
                        }]
                    })
                    .to_string()
                } else {
                    let mut obj =
                        serde_json::json!({"data": make_songs("cp", p * 100, 100, false)});
                    if let Some(n) = next {
                        obj["next"] = serde_json::json!(n);
                    }
                    obj.to_string()
                }
            })
            .collect();
        let lib_pl_pages: Vec<String> = (0..10)
            .map(|p| {
                let next = (p + 1 < 10).then(|| {
                    format!(
                        "/v1/me/library/playlists/p.bench/tracks?offset={}",
                        (p + 1) * 100
                    )
                });
                if p == 0 {
                    let mut tr = serde_json::json!({"data": make_songs("lp", 0, 100, true)});
                    if let Some(n) = next {
                        tr["next"] = serde_json::json!(n);
                    }
                    serde_json::json!({
                        "data": [{
                            "id": "p.bench",
                            "type": "library-playlists",
                            "attributes": {"name": "Library 1000", "canEdit": true},
                            "relationships": {"tracks": tr}
                        }]
                    })
                    .to_string()
                } else {
                    let mut obj = serde_json::json!({"data": make_songs("lp", p * 100, 100, true)});
                    if let Some(n) = next {
                        obj["next"] = serde_json::json!(n);
                    }
                    obj.to_string()
                }
            })
            .collect();

        let server = BenchServer::start(move |path| {
            if path.starts_with("/v1/storefronts/") {
                (Duration::ZERO, 200, sf_json.clone())
            } else if path.contains("/albums/alb-std?") {
                (RTT, 200, std_album.clone())
            } else if path.contains("/albums/alb-large/tracks?offset=100") {
                (RTT, 200, large_album_p2.clone())
            } else if path.contains("/albums/alb-large?") {
                (RTT, 200, large_album_p1.clone())
            } else if path.contains("/me/library/albums/l.bench?") {
                (RTT, 200, lib_album.clone())
            } else if path.contains("/albums/alb-lib-cat?") {
                (RTT, 200, lib_cat_album.clone())
            } else if path.contains("/albums/alb-slow?") {
                (SLOW_TTFB, 200, slow_album.clone())
            } else if path.contains("/artists/") {
                (RTT, 200, artist_ctx.clone())
            } else if path.contains("/playlists/pl.bench/tracks?offset=") {
                let off: usize = path
                    .split("offset=")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(100);
                let body = if off < 1000 {
                    cat_pl_pages[off / 100].clone()
                } else {
                    r#"{"data":[]}"#.to_string()
                };
                (RTT, 200, body)
            } else if path.contains("/playlists/pl.bench?") {
                (RTT, 200, cat_pl_pages[0].clone())
            } else if path.contains("/playlists/p.bench/tracks?offset=") {
                let off: usize = path
                    .split("offset=")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(100);
                let body = if off < 1000 {
                    lib_pl_pages[off / 100].clone()
                } else {
                    r#"{"data":[]}"#.to_string()
                };
                (RTT, 200, body)
            } else if path.contains("/playlists/p.bench?") {
                (RTT, 200, lib_pl_pages[0].clone())
            } else {
                (Duration::ZERO, 404, "{}".into())
            }
        });

        let client = AppleMusic::with_test_base(
            Credentials {
                developer_token: "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxOTk5OTk5OTk5fQ.sig".into(),
                media_user_token: "mut-bench".into(),
                storefront: "us".into(),
            },
            server.base.clone(),
            bench_agent(),
        );
        // Warm storefront + keep-alive pool.
        let _ = client.locale_tag().unwrap();

        println!(
            "\n=== BENCHMARK (RTT = {}ms, SLOW_TTFB = {}ms) ===",
            RTT.as_millis(),
            SLOW_TTFB.as_millis()
        );

        // 1. Standard catalog album (15 tracks) — 1-RTT album_summary + async album_details
        server.clear();
        let t0 = Instant::now();
        let core = client.album_summary("alb-std").unwrap();
        let ttft = t0.elapsed();
        let reqs_first = server.requests();
        let details = client.album_details("alb-std", &core).unwrap();
        let total = t0.elapsed();
        println!(
            "catalog_album_15:     TTFT={:>5}ms  blocking_RTTs={}  total={:>5}ms  tracks={}  related={}  more_by={}  first_query={}",
            ttft.as_millis(),
            reqs_first.len(),
            total.as_millis(),
            core.album.tracks.len(),
            details.related.len(),
            details.more_by.len(),
            reqs_first.first().map(String::as_str).unwrap_or("")
        );

        // 2. Large catalog album (120 tracks, 2 pages) — all track pages before Ready; details additive
        server.clear();
        let t0 = Instant::now();
        let core_lg = client.album_summary("alb-large").unwrap();
        let ttft = t0.elapsed();
        let reqs_first = server.requests();
        let details_lg = client.album_details("alb-large", &core_lg).unwrap();
        let total = t0.elapsed();
        println!(
            "catalog_album_120:    TTFT={:>5}ms  blocking_RTTs={}  total={:>5}ms  first_tracks={}  total_tracks={}",
            ttft.as_millis(),
            reqs_first.len(),
            total.as_millis(),
            core_lg.album.tracks.len(),
            core_lg.album.tracks.len() + details_lg.extra_tracks.len()
        );

        // 3. Library album (l.bench with catalog link) — full catalog enrichment before Ready
        server.clear();
        let t0 = Instant::now();
        let core_lib = client.album_summary("l.bench").unwrap();
        let ready = t0.elapsed();
        let reqs_first = server.requests();
        let details_lib = client.album_details("l.bench", &core_lib).unwrap();
        let total = t0.elapsed();
        println!(
            "library_album_12:     ready={:>5}ms  blocking_RTTs={}  total={:>5}ms  tracks={}  needs_details={}  details_tracks={}",
            ready.as_millis(),
            reqs_first.len(),
            total.as_millis(),
            core_lib.album.tracks.len(),
            core_lib.needs_details,
            details_lib.extra_tracks.len()
        );

        // 4. Large catalog playlist (1,000 tracks, 10 pages) — complete load before Ready
        server.clear();
        let t0 = Instant::now();
        let playlist = client.playlist("pl.bench").unwrap();
        let elapsed = t0.elapsed();
        let reqs = server.requests();
        println!(
            "catalog_playlist_1k:  complete={:>5}ms  requests={}  tracks={}  first_query={}",
            elapsed.as_millis(),
            reqs.len(),
            playlist.tracks.len(),
            reqs.first().map(String::as_str).unwrap_or("")
        );

        // 5. Large library playlist (1,000 tracks, 10 pages) — complete load before Ready
        server.clear();
        let t0 = Instant::now();
        let playlist = client.playlist("p.bench").unwrap();
        let elapsed = t0.elapsed();
        let reqs = server.requests();
        println!(
            "library_playlist_1k:  complete={:>5}ms  requests={}  tracks={}",
            elapsed.as_millis(),
            reqs.len(),
            playlist.tracks.len()
        );

        // 6. Warm keep-alive slow-TTFB (2.3s) request
        let _ = client.locale_tag();
        server.clear();
        let t0 = Instant::now();
        let _ = client
            .get_catalog_typed::<ApiPage<RawResource>>(
                "/v1/catalog/us/albums/alb-slow",
                &[("include", ALBUM_INCLUDE)],
            )
            .unwrap();
        let elapsed = t0.elapsed();
        let reqs = server.requests();
        println!(
            "warm_keepalive_2300ms: elapsed={:>5}ms  attempts={}",
            elapsed.as_millis(),
            reqs.len()
        );
    }

    #[test]
    fn album_summary_returns_tracks_in_one_rtt_and_details_enriches_asynchronously() {
        let (sf_json, artist_json, album_json) = (
            fixture("storefront.json"),
            fixture("artist_views.json"),
            fixture("album_views.json"),
        );
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/artists/5468295") {
                Some((200, artist_json.clone()))
            } else if path.contains("/albums/697194953") {
                Some((200, album_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let core = client.album_summary("697194953").unwrap();
        assert_eq!(server.total_requests(), 1, "album_summary must take 1 RTT");
        assert_eq!(server.count_matching("/artists/5468295"), 0);
        let first_path = server.paths.lock().unwrap()[0].1.clone();
        assert!(!first_path.contains("extendedAssetUrls"));
        assert!(!first_path.contains("composers"));
        assert!(!first_path.contains("views="));
        assert_eq!(
            core.album.tracks.len(),
            2,
            "single-page album includes every track in the 1-RTT response"
        );
        assert!(core.extra_tracks_next.is_none());
        assert!(core.needs_details);

        server.clear_requests();
        let details = client.album_details("697194953", &core).unwrap();
        assert_eq!(server.count_matching("/albums/697194953"), 1);
        assert_eq!(server.count_matching("/artists/5468295"), 1);
        assert!(details.catalog_album.is_none());
        assert!(
            details.extra_tracks.is_empty(),
            "details only adds shelves and popularity, never tracks"
        );
        assert!(!details.related.is_empty());
        assert!(!details.other_versions.is_empty());
        assert!(!details.top_songs.is_empty());
    }

    #[test]
    fn album_summary_loads_every_track_page_before_returning() {
        let sf_json = fixture("storefront.json");
        let song = |id: &str, name: &str| {
            serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": name,
                    "playParams": {"id": id, "kind": "song"}
                }
            })
        };
        let page1 = serde_json::json!({
            "data": [{
                "id": "alb.paged",
                "type": "albums",
                "attributes": {
                    "name": "Paged Album",
                    "artistName": "Paged Artist",
                    "genreNames": ["Electronic"],
                    "releaseDate": "2024-01-02"
                },
                "relationships": {
                    "tracks": {
                        "data": [song("1", "One"), song("2", "Two")],
                        "next": "/v1/catalog/us/albums/alb.paged/tracks?offset=2"
                    }
                }
            }]
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": [song("3", "Three")]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/albums/alb.paged/tracks") {
                Some((200, page2.clone()))
            } else if path.contains("/albums/alb.paged") {
                Some((200, page1.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let core = client.album_summary("alb.paged").unwrap();
        assert!(core.extra_tracks_next.is_none());
        assert_eq!(
            core.album
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3"]
        );
        assert!(core.album.tracks.iter().all(|t| {
            t.album == "Paged Album"
                && t.album_id.as_deref() == Some("alb.paged")
                && t.artist == "Paged Artist"
                && t.genre.as_deref() == Some("Electronic")
                && t.release_date.as_deref() == Some("2024-01-02")
        }));
        assert_eq!(server.count_matching("/albums/alb.paged/tracks"), 1);
        assert_eq!(
            server.total_requests(),
            2,
            "album_summary waits for all track pages before returning"
        );
    }

    #[test]
    fn album_summary_resolves_library_catalog_tracks_before_returning() {
        let sf_json = fixture("storefront.json");
        let lib_json = serde_json::json!({
            "data": [{
                "id": "l.libalbum",
                "type": "library-albums",
                "attributes": {
                    "name": "Library Copy",
                    "artistName": "Library Artist",
                    "dateAdded": "2025-01-01T00:00:00Z"
                },
                "relationships": {
                    "catalog": {"data": [{"id": "alb.catalog", "type": "albums"}]},
                    "tracks": {
                        "data": [{
                            "id": "i.libtrack",
                            "type": "library-songs",
                            "attributes": {
                                "name": "Library Track",
                                "playParams": {
                                    "id": "i.libtrack",
                                    "catalogId": "libcat",
                                    "kind": "song"
                                }
                            }
                        }]
                    }
                }
            }]
        })
        .to_string();
        let mut catalog_value = serde_json::json!({
            "data": [{
                "id": "alb.catalog",
                "type": "albums",
                "attributes": {
                    "name": "Catalog Album",
                    "artistName": "Catalog Artist",
                    "releaseDate": "2024-02-03",
                    "genreNames": ["Pop"]
                },
                "relationships": {
                    "artists": {"data": [{"id": "art.cat", "type": "artists"}]},
                    "tracks": {
                        "data": [
                            {"id": "cat1", "type": "songs", "attributes": {"name": "Catalog One", "playParams": {"id": "cat1", "kind": "song"}}},
                            {"id": "cat2", "type": "songs", "attributes": {"name": "Catalog Two", "playParams": {"id": "cat2", "kind": "song"}}}
                        ]
                    }
                }
            }]
        });
        let catalog_json = catalog_value.to_string();
        catalog_value["data"][0]["views"] = serde_json::json!({
            "related-albums": {"data": [{"id": "rel.1", "type": "albums", "attributes": {"name": "Related", "artistName": "Other"}}]},
            "other-versions": {"data": [{"id": "alt.1", "type": "albums", "attributes": {"name": "Deluxe", "artistName": "Catalog Artist"}}]}
        });
        let catalog_views_json = catalog_value.to_string();
        let artist_json = serde_json::json!({
            "data": [{
                "id": "art.cat",
                "type": "artists",
                "attributes": {"name": "Catalog Artist"},
                "relationships": {
                    "albums": {"data": [{"id": "more.1", "type": "albums", "attributes": {"name": "More", "artistName": "Catalog Artist"}}]}
                },
                "views": {
                    "top-songs": {"data": [{"id": "cat1", "type": "songs", "attributes": {"name": "Catalog One", "artistName": "Catalog Artist", "playParams": {"id": "cat1", "kind": "song"}}}]}
                }
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/me/library/albums/l.libalbum") {
                Some((200, lib_json.clone()))
            } else if path.contains("/artists/art.cat") {
                Some((200, artist_json.clone()))
            } else if path.contains("/albums/alb.catalog") {
                if path.contains("views=") {
                    Some((200, catalog_views_json.clone()))
                } else {
                    Some((200, catalog_json.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let core = client.album_summary("l.libalbum").unwrap();
        assert!(
            core.needs_details,
            "linked library albums defer secondary details"
        );
        assert!(core.extra_tracks_next.is_none());
        assert_eq!(core.album.id, "alb.catalog");
        assert_eq!(core.catalog_id.as_deref(), Some("alb.catalog"));
        assert!(core.album.in_library);
        assert_eq!(
            core.album.date_added.as_deref(),
            Some("2025-01-01T00:00:00Z")
        );
        assert_eq!(
            core.album
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["cat1", "cat2"]
        );
        assert_eq!(
            core.album
                .tracks
                .iter()
                .map(|t| t.title.as_str())
                .collect::<Vec<_>>(),
            ["Catalog One", "Catalog Two"]
        );
        assert!(core.album.more_by.is_empty());
        assert!(core.album.related.is_empty());
        assert!(core.album.other_versions.is_empty());
        assert_eq!(server.count_matching("/me/library/albums/l.libalbum"), 1);
        assert_eq!(server.count_matching("/albums/alb.catalog"), 1);
        assert_eq!(
            server.count_matching("/artists/art.cat"),
            0,
            "summary must defer artist enrichment"
        );
        assert_eq!(
            server.total_requests(),
            2,
            "library album summary must take 2 RTTs"
        );
        assert!(
            !server
                .paths
                .lock()
                .unwrap()
                .iter()
                .any(|(_, p)| p.contains("/albums/alb.catalog") && p.contains("views=")),
            "summary must defer album views to details"
        );

        server.clear_requests();
        let details = client.album_details("l.libalbum", &core).unwrap();
        assert!(
            details.catalog_album.is_none(),
            "library album enrichment must not replace tracks after Ready"
        );
        assert!(details.extra_tracks.is_empty());
        assert!(!details.more_by.is_empty());
        assert!(!details.related.is_empty());
        assert!(!details.other_versions.is_empty());
        assert!(!details.top_songs.is_empty());
        assert!(!details.incomplete);
        assert_eq!(server.count_matching("/albums/alb.catalog"), 1);
        assert!(
            server
                .paths
                .lock()
                .unwrap()
                .iter()
                .any(|(_, p)| p.contains("/albums/alb.catalog") && p.contains("views="))
        );
        assert_eq!(server.count_matching("/artists/art.cat"), 1);
        assert_eq!(server.total_requests(), 2);
        assert_eq!(
            core.album
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["cat1", "cat2"]
        );
    }

    #[test]
    fn album_summary_loads_every_library_catalog_track_page_before_returning() {
        let sf_json = fixture("storefront.json");
        let lib_json = serde_json::json!({
            "data": [{
                "id": "l.pagedlib",
                "type": "library-albums",
                "attributes": {
                    "name": "Library Copy",
                    "artistName": "Paged Artist",
                    "dateAdded": "2025-01-01T00:00:00Z"
                },
                "relationships": {
                    "catalog": {"data": [{"id": "alb.pagedcat", "type": "albums"}]}
                }
            }]
        })
        .to_string();
        let song = |id: &str, name: &str| {
            serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": name,
                    "playParams": {"id": id, "kind": "song"}
                }
            })
        };
        let page1 = serde_json::json!({
            "data": [{
                "id": "alb.pagedcat",
                "type": "albums",
                "attributes": {
                    "name": "Paged Catalog Album",
                    "artistName": "Paged Artist",
                    "genreNames": ["Electronic"],
                    "releaseDate": "2024-01-02"
                },
                "relationships": {
                    "tracks": {
                        "data": [song("1", "One"), song("2", "Two")],
                        "next": "/v1/catalog/us/albums/alb.pagedcat/tracks?offset=2"
                    }
                }
            }]
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": [song("3", "Three")]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/me/library/albums/l.pagedlib") {
                Some((200, lib_json.clone()))
            } else if path.contains("/albums/alb.pagedcat/tracks") {
                Some((200, page2.clone()))
            } else if path.contains("/albums/alb.pagedcat") {
                Some((200, page1.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let core = client.album_summary("l.pagedlib").unwrap();
        assert!(core.needs_details);
        assert!(core.extra_tracks_next.is_none());
        assert_eq!(core.album.id, "alb.pagedcat");
        assert_eq!(
            core.album
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3"]
        );
        assert!(core.album.tracks.iter().all(|t| {
            t.album == "Paged Catalog Album"
                && t.album_id.as_deref() == Some("alb.pagedcat")
                && t.artist == "Paged Artist"
                && t.genre.as_deref() == Some("Electronic")
                && t.release_date.as_deref() == Some("2024-01-02")
        }));
        assert_eq!(server.count_matching("/me/library/albums/l.pagedlib"), 1);
        assert_eq!(server.count_matching("/albums/alb.pagedcat?"), 1);
        assert_eq!(server.count_matching("/albums/alb.pagedcat/tracks"), 1);
        assert_eq!(server.count_matching("/artists/"), 0);
        assert_eq!(
            server.total_requests(),
            3,
            "library album summary waits for every catalog track page before returning"
        );
    }

    #[test]
    fn playlist_loads_every_page_completely_before_returning() {
        let sf_json = fixture("storefront.json");
        let page1 = serde_json::json!({
            "data": [{
                "id": "pl.stream",
                "type": "playlists",
                "attributes": {"name": "Streamed"},
                "relationships": {
                    "tracks": {
                        "data": [
                            {"id": "1", "type": "songs", "attributes": {"name": "One", "artistName": "A", "playParams": {"id": "1", "kind": "song"}}}
                        ],
                        "next": "/v1/catalog/us/playlists/pl.stream/tracks?offset=1"
                    }
                }
            }]
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": [
                {"id": "2", "type": "songs", "attributes": {"name": "Two", "artistName": "A", "playParams": {"id": "2", "kind": "song"}}}
            ],
            "next": "/v1/catalog/us/playlists/pl.stream/tracks?offset=2"
        })
        .to_string();
        let page3 = serde_json::json!({
            "data": [
                {"id": "3", "type": "songs", "attributes": {"name": "Three", "artistName": "A", "playParams": {"id": "3", "kind": "song"}}}
            ]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("offset=1") {
                Some((200, page2.clone()))
            } else if path.contains("offset=2") {
                Some((200, page3.clone()))
            } else if path.contains("/playlists/pl.stream/tracks?offset=") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.contains("/playlists/pl.stream?") {
                Some((200, page1.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let playlist = client.playlist("pl.stream").unwrap();
        assert_eq!(playlist.id, "pl.stream");
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3"]
        );
        assert!(
            playlist
                .tracks
                .iter()
                .all(|t| t.source == Some(lyra_core::PlaySource::Playlist("pl.stream".into())))
        );
        let paths = server.paths.lock().unwrap();
        let track_requests = paths
            .iter()
            .filter(|(_, path)| path.contains("/tracks?offset="))
            .count();
        assert!(
            (2..=4).contains(&track_requests),
            "required pages plus at most one speculative batch: {track_requests}"
        );
        assert_eq!(
            paths.len(),
            1 + track_requests,
            "page 1 plus the speculative parallel track batch"
        );
        let first_path = &paths[0].1;
        assert!(!first_path.contains("albums"));
    }

    #[test]
    fn playlist_returns_multi_page_tracks_in_order_across_parallel_batches() {
        fn track(n: usize) -> serde_json::Value {
            let id = n.to_string();
            serde_json::json!({
                "id": id.clone(),
                "type": "songs",
                "attributes": {
                    "name": format!("Track {n}"),
                    "artistName": "A",
                    "playParams": {"id": id, "kind": "song"}
                }
            })
        }
        const TOTAL: usize = 14;
        let sf_json = fixture("storefront.json");
        let first_page = serde_json::json!({
            "data": [{
                "id": "pl.multi",
                "type": "playlists",
                "attributes": {"name": "Multi"},
                "relationships": {
                    "tracks": {
                        "data": [track(0), track(1)],
                        "next": "/v1/catalog/us/playlists/pl.multi/tracks?offset=2"
                    }
                }
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/playlists/pl.multi/tracks?offset=") {
                let off: usize = path
                    .split("offset=")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(TOTAL);
                let data: Vec<_> = (off..(off + 2).min(TOTAL)).map(track).collect();
                let mut page = serde_json::json!({"data": data});
                if off + 2 < TOTAL {
                    page["next"] = serde_json::json!(format!(
                        "/v1/catalog/us/playlists/pl.multi/tracks?offset={}",
                        off + 2
                    ));
                }
                Some((200, page.to_string()))
            } else if path.contains("/playlists/pl.multi?") {
                Some((200, first_page.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let playlist = client.playlist("pl.multi").unwrap();
        assert_eq!(playlist.id, "pl.multi");
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            (0..TOTAL).map(|n| n.to_string()).collect::<Vec<_>>()
        );
        assert!(
            playlist
                .tracks
                .iter()
                .all(|t| t.source == Some(lyra_core::PlaySource::Playlist("pl.multi".into())))
        );
        let paths = server.paths.lock().unwrap();
        let track_requests = paths
            .iter()
            .filter(|(_, path)| path.contains("/tracks?offset="))
            .count();
        assert!(
            (7..=8).contains(&track_requests),
            "required pages plus at most one speculative batch: {track_requests}"
        );
        assert_eq!(
            paths.len(),
            1 + track_requests,
            "page 1 plus two parallel batches"
        );
    }

    #[test]
    fn speculative_playlist_401_does_not_end_the_session_unless_the_cursor_needs_it() {
        let sf_json = fixture("storefront.json");
        let track = |id: &str| {
            serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": format!("Track {id}"),
                    "artistName": "Artist",
                    "playParams": {"id": id, "kind": "song"}
                }
            })
        };
        let first_page = serde_json::json!({
            "data": [{
                "id": "pl.spec",
                "type": "playlists",
                "attributes": {"name": "Speculative"},
                "relationships": {
                    "tracks": {
                        "data": [track("0"), track("1")],
                        "next": "/v1/catalog/us/playlists/pl.spec/tracks?offset=2"
                    }
                }
            }]
        })
        .to_string();
        let page_full = serde_json::json!({
            "data": [track("2"), track("3")],
            "next": "/v1/catalog/us/playlists/pl.spec/tracks?offset=4"
        })
        .to_string();
        let page_short = serde_json::json!({
            "data": [track("4")]
        })
        .to_string();
        let unused_sf = sf_json.clone();
        let unused_first = first_page.clone();
        let unused_full = page_full.clone();
        let unused_server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, unused_sf.clone()))
            } else if path.contains("/playlists/pl.spec/tracks?offset=") {
                if path.contains("offset=2") {
                    Some((200, unused_full.clone()))
                } else if path.contains("offset=4") {
                    Some((200, page_short.clone()))
                } else {
                    Some((401, "{}".into()))
                }
            } else if path.contains("/playlists/pl.spec?") {
                Some((200, unused_first.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&unused_server.base, "us");
        *lock(&client.inner.next_token) = Some("next-token".into());
        let _ = client.locale_tag().unwrap();
        unused_server.clear_requests();
        forbid_retries_on_this_thread();

        let playlist = client.playlist("pl.spec").unwrap();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["0", "1", "2", "3", "4"]
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        while (unused_server.count_matching("offset=6") < 2
            || unused_server.count_matching("offset=8") < 2)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(unused_server.count_matching("offset=6"), 2);
        assert_eq!(unused_server.count_matching("offset=8"), 2);
        thread::sleep(Duration::from_millis(50));
        assert!(
            !client.session_ended(),
            "unused speculative 401 pages must not end the session"
        );
        assert_eq!(client.credentials().media_user_token, "mut-test");

        let required_server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/playlists/pl.spec/tracks?offset=") {
                if path.contains("offset=2") {
                    Some((200, page_full.clone()))
                } else if path.contains("offset=4") {
                    Some((401, "{}".into()))
                } else {
                    Some((404, "{}".into()))
                }
            } else if path.contains("/playlists/pl.spec?") {
                Some((200, first_page.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&required_server.base, "us");
        *lock(&client.inner.next_token) = Some("next-token".into());
        let _ = client.locale_tag().unwrap();
        forbid_retries_on_this_thread();

        assert!(matches!(
            client.playlist("pl.spec"),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert!(client.session_ended());
        assert!(client.credentials().media_user_token.is_empty());
    }

    #[test]
    fn album_details_keeps_successful_enrichment_and_flags_retryable_failures() {
        let sf_json = fixture("storefront.json");
        let views_json = serde_json::json!({
            "data": [{
                "id": "alb.part",
                "type": "albums",
                "attributes": {"name": "Partial", "artistName": "Part Artist"},
                "views": {
                    "related-albums": {
                        "data": [{"id": "rel-1", "type": "albums", "attributes": {"name": "Related", "artistName": "Other"}}]
                    },
                    "other-versions": {
                        "data": [{"id": "alt-1", "type": "albums", "attributes": {"name": "Deluxe", "artistName": "Part Artist"}}]
                    }
                }
            }]
        })
        .to_string();
        let artist_json = serde_json::json!({
            "data": [{
                "id": "art.part",
                "type": "artists",
                "attributes": {"name": "Part Artist"},
                "relationships": {
                    "albums": {
                        "data": [{"id": "more-1", "type": "albums", "attributes": {"name": "More Album", "artistName": "Part Artist"}}]
                    }
                },
                "views": {
                    "top-songs": {
                        "data": [{
                            "id": "10000",
                            "type": "songs",
                            "attributes": {
                                "name": "Popular",
                                "artistName": "Part Artist",
                                "playParams": {"id": "10000", "kind": "song"}
                            }
                        }]
                    }
                }
            }]
        })
        .to_string();
        for fail_views in [true, false] {
            let sf_json = sf_json.clone();
            let views_json = views_json.clone();
            let artist_json = artist_json.clone();
            let server = FakeAmp::start(move |_, path, _| {
                if path.starts_with("/v1/storefronts/") {
                    Some((200, sf_json.clone()))
                } else if path.contains("/albums/alb.part") {
                    if fail_views {
                        Some((500, "{}".into()))
                    } else {
                        Some((200, views_json.clone()))
                    }
                } else if path.contains("/artists/art.part") {
                    if fail_views {
                        Some((200, artist_json.clone()))
                    } else {
                        Some((500, "{}".into()))
                    }
                } else {
                    Some((404, "{}".into()))
                }
            });
            let client = test_client(&server.base, "us");
            let _ = client.locale_tag().unwrap();
            forbid_retries_on_this_thread();
            let core = AlbumCore {
                album: Album {
                    id: "alb.part".into(),
                    title: "Partial".into(),
                    artist_id: Some("art.part".into()),
                    ..Album::default()
                },
                extra_tracks_next: None,
                catalog_id: None,
                needs_details: true,
            };
            let details = client.album_details("alb.part", &core).unwrap();
            assert!(
                details.incomplete,
                "retryable enrichment failure must be flagged"
            );
            if fail_views {
                assert!(details.related.is_empty());
                assert!(details.other_versions.is_empty());
                assert_eq!(
                    details
                        .more_by
                        .iter()
                        .map(|a| a.id.as_str())
                        .collect::<Vec<_>>(),
                    ["more-1"]
                );
                assert_eq!(details.top_songs.len(), 1);
            } else {
                assert!(details.more_by.is_empty());
                assert!(details.top_songs.is_empty());
                assert_eq!(
                    details
                        .related
                        .iter()
                        .map(|a| a.id.as_str())
                        .collect::<Vec<_>>(),
                    ["rel-1"]
                );
                assert_eq!(
                    details
                        .other_versions
                        .iter()
                        .map(|a| a.id.as_str())
                        .collect::<Vec<_>>(),
                    ["alt-1"]
                );
            }
        }
    }

    fn library_item_page(
        kind: &str,
        offset: usize,
        count: usize,
        next: Option<usize>,
        limit: usize,
    ) -> String {
        let data: Vec<serde_json::Value> = (0..count)
            .map(|i| {
                let title = format!("item-{kind}-{offset}-{i}");
                match kind {
                    "songs" => serde_json::json!({
                        "id": format!("i.s{offset}-{i}"),
                        "type": "library-songs",
                        "attributes": {
                            "name": title,
                            "artistName": "Artist",
                            "playParams": {
                                "id": format!("i.s{offset}-{i}"),
                                "catalogId": format!("{}", 1_000_000 + offset * 1000 + i),
                                "kind": "song"
                            }
                        }
                    }),
                    "albums" | "recent" => serde_json::json!({
                        "id": format!("l.a{offset}-{i}"),
                        "type": "library-albums",
                        "attributes": {"name": title, "artistName": "Artist"}
                    }),
                    "playlists" => serde_json::json!({
                        "id": format!("p.{offset}-{i}"),
                        "type": "library-playlists",
                        "attributes": {"name": title, "canEdit": true}
                    }),
                    "artists" => serde_json::json!({
                        "id": format!("r.{offset}-{i}"),
                        "type": "library-artists",
                        "attributes": {"name": title}
                    }),
                    _ => unreachable!(),
                }
            })
            .collect();
        let mut page = serde_json::json!({ "data": data });
        if let Some(next) = next {
            let path = match kind {
                "songs" => "/v1/me/library/songs",
                "albums" => "/v1/me/library/albums",
                "playlists" => "/v1/me/library/playlists",
                "artists" => "/v1/me/library/artists",
                "recent" => "/v1/me/library/recently-added",
                _ => unreachable!(),
            };
            page["next"] = serde_json::json!(format!("{path}?limit={limit}&offset={next}"));
        }
        page.to_string()
    }

    #[test]
    fn library_complete_loads_parallelize_later_offsets_preserve_order_and_stop_on_short() {
        for (kind, step) in [
            ("songs", 100usize),
            ("albums", 100),
            ("playlists", 100),
            ("artists", 100),
            ("recent", 25),
        ] {
            // First page is one request; the four speculative later offsets must all
            // arrive before any is answered. Sequential fetching times out and fails.
            let overlap = Overlap::new(&[1, 5, 5, 5, 5]);
            let server = FakeAmp::start(move |_, path, seq| {
                let prefix = match kind {
                    "songs" => "/v1/me/library/songs",
                    "albums" => "/v1/me/library/albums",
                    "playlists" => "/v1/me/library/playlists",
                    "artists" => "/v1/me/library/artists",
                    "recent" => "/v1/me/library/recently-added",
                    _ => unreachable!(),
                };
                if !path.starts_with(prefix) {
                    return Some((404, "{}".into()));
                }
                if !overlap.reached(seq) {
                    return Some((500, "{}".into()));
                }
                let offset: usize = path
                    .split("offset=")
                    .nth(1)
                    .and_then(|tail| tail.split('&').next())
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                let body = if offset == 0 {
                    library_item_page(kind, 0, step, Some(step), step)
                } else if offset == step {
                    library_item_page(kind, offset, step, Some(step * 2), step)
                } else if offset == step * 2 {
                    library_item_page(kind, offset, 1, None, step)
                } else {
                    library_item_page(kind, offset, step, Some(offset + step), step)
                };
                Some((200, body))
            });
            let client = test_client(&server.base, "us");
            let started = Instant::now();
            let titles: Vec<String> = match kind {
                "songs" => Catalog::library_songs(&client, 0)
                    .unwrap()
                    .into_iter()
                    .map(|track| track.title)
                    .collect(),
                "albums" => Catalog::library_albums(&client)
                    .unwrap()
                    .into_iter()
                    .map(|album| album.title)
                    .collect(),
                "playlists" => Catalog::library_playlists(&client)
                    .unwrap()
                    .into_iter()
                    .map(|playlist| playlist.title)
                    .collect(),
                "artists" => Catalog::library_artists(&client)
                    .unwrap()
                    .into_iter()
                    .map(|artist| artist.name)
                    .collect(),
                "recent" => Catalog::recently_added(&client)
                    .unwrap()
                    .into_iter()
                    .map(|item| item.title().to_string())
                    .collect(),
                _ => unreachable!(),
            };
            let elapsed = started.elapsed();
            assert_eq!(
                server.total_requests(),
                5,
                "{kind}: page 1 plus one parallel batch"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "{kind}: parallel batch waited sequentially ({elapsed:?})"
            );
            assert_eq!(titles.len(), step * 2 + 1, "{kind}");
            assert_eq!(titles.first().unwrap(), &format!("item-{kind}-0-0"));
            assert_eq!(
                titles.last().unwrap(),
                &format!("item-{kind}-{}-0", step * 2)
            );
            assert!(
                !titles
                    .iter()
                    .any(|title| title.contains(&format!("-{}-", step * 3))),
                "{kind}: speculative pages after the short page were kept"
            );
        }
    }

    #[test]
    fn library_songs_fallback_runs_only_before_page_one_is_delivered() {
        let page1 = serde_json::json!({
            "data": [{
                "id": "i.one",
                "type": "library-songs",
                "attributes": {
                    "name": "One",
                    "artistName": "Artist",
                    "playParams": {"id": "i.one", "catalogId": "1", "kind": "song"}
                }
            }],
            "next": "/v1/me/library/songs?offset=100"
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/library/songs") {
                if path.contains("offset=100") {
                    Some((400, "{}".into()))
                } else {
                    Some((200, page1.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(Catalog::library_songs(&client, 0).is_err());
        assert_eq!(
            server.total_requests(),
            2,
            "no fallback re-read after page 1"
        );
        assert_eq!(server.count_matching("offset=0"), 1);
        assert_eq!(server.count_matching("sort=-dateAdded"), 2);
    }

    #[test]
    fn artist_album_pages_fetch_in_parallel_keep_order_and_stop_on_short() {
        let warm_sf = fixture("storefront.json");
        let album = |offset: usize, i: usize| {
            serde_json::json!({
                "id": format!("alb-{offset}-{i}"),
                "type": "albums",
                "attributes": {
                    "name": format!("Album {offset}-{i}"),
                    "artistName": "Artist"
                }
            })
        };
        let initial_albums: Vec<_> = (0..100).map(|i| album(0, i)).collect();
        let artist_json = serde_json::json!({
            "data": [{
                "id": "art1",
                "type": "artists",
                "attributes": {"name": "Artist"},
                "relationships": {"albums": {
                    "data": initial_albums,
                    "next": "/v1/catalog/us/artists/art1/albums?limit=100&offset=100"
                }}
            }]
        })
        .to_string();
        // seq 0 is the warmed storefront lookup; seq 1 is the artist page; seq 2..5 are
        // the four parallel later album offsets.
        let overlap = Overlap::new(&[0, 1, 5, 5, 5, 5]);
        let server = FakeAmp::start(move |_, path, seq| {
            if path.starts_with("/v1/storefronts/") {
                return Some((200, warm_sf.clone()));
            }
            if path.starts_with("/v1/catalog/us/artists/art1/albums?") {
                if !overlap.reached(seq) {
                    return Some((500, "{}".into()));
                }
                let offset: usize = path
                    .split("offset=")
                    .nth(1)
                    .and_then(|tail| tail.split('&').next())
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                let (count, next) = if offset == 200 {
                    (1, None)
                } else {
                    (100, Some(offset + 100))
                };
                let data: Vec<_> = (0..count).map(|i| album(offset, i)).collect();
                let mut page = serde_json::json!({ "data": data });
                if let Some(next) = next {
                    page["next"] = serde_json::json!(format!(
                        "/v1/catalog/us/artists/art1/albums?limit=100&offset={next}"
                    ));
                }
                return Some((200, page.to_string()));
            }
            if path.starts_with("/v1/catalog/us/artists/art1?") {
                if !overlap.reached(seq) {
                    return Some((500, "{}".into()));
                }
                return Some((200, artist_json.clone()));
            }
            Some((404, "{}".into()))
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        let started = Instant::now();
        let artist = Catalog::artist(&client, "art1").unwrap();
        let elapsed = started.elapsed();
        assert_eq!(server.total_requests(), 5);
        assert!(
            elapsed < Duration::from_secs(1),
            "artist album pages waited sequentially ({elapsed:?})"
        );
        assert_eq!(artist.albums.len(), 201);
        assert_eq!(artist.albums.first().unwrap().id, "alb-0-0");
        assert_eq!(artist.albums.last().unwrap().id, "alb-200-0");
        assert!(
            !artist
                .albums
                .iter()
                .any(|a| a.id.starts_with("alb-300-") || a.id.starts_with("alb-400-")),
            "pages after the short page were discarded"
        );
    }

    #[test]
    fn home_recommendation_outer_pages_fetch_in_parallel_and_keep_order() {
        let warm_sf = fixture("storefront.json");
        let rec = |offset: usize, i: usize| {
            serde_json::json!({
                "id": format!("rec-{offset}-{i}"),
                "type": "personal-recommendation",
                "attributes": {
                    "title": {"stringForDisplay": format!("Rec {offset}-{i}")}
                },
                "relationships": {"contents": {"data": [{
                    "id": format!("alb-{offset}-{i}"),
                    "type": "albums",
                    "attributes": {
                        "name": format!("Album {offset}-{i}"),
                        "artistName": "Artist"
                    }
                }]}}
            })
        };
        // seq 0 is the warmed storefront; seq 1 is recommendation page one; seq 2..4 are
        // the three parallel later recommendation offsets.
        let overlap = Overlap::new(&[0, 1, 4, 4, 4]);
        let server = FakeAmp::start(move |_, path, seq| {
            if path.starts_with("/v1/storefronts/") {
                return Some((200, warm_sf.clone()));
            }
            if !path.starts_with("/v1/me/recommendations") {
                return Some((404, "{}".into()));
            }
            if !overlap.reached(seq) {
                return Some((500, "{}".into()));
            }
            let offset: usize = path
                .split("offset=")
                .nth(1)
                .and_then(|tail| tail.split('&').next())
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let (count, next) = match offset {
                0 => (2, Some(2)),
                2 => (2, Some(4)),
                4 => (2, Some(6)),
                _ => (1, None),
            };
            let data: Vec<_> = (0..count).map(|i| rec(offset, i)).collect();
            let mut page = serde_json::json!({ "data": data });
            if let Some(next) = next {
                page["next"] =
                    serde_json::json!(format!("/v1/me/recommendations?limit=2&offset={next}"));
            }
            Some((200, page.to_string()))
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        let started = Instant::now();
        let mapped = client.load_recommendations().unwrap();
        let elapsed = started.elapsed();
        assert_eq!(server.total_requests(), 4);
        assert!(
            elapsed < Duration::from_secs(1),
            "recommendation pages waited sequentially ({elapsed:?})"
        );
        let shelf_ids: Vec<_> = mapped.shelves.iter().map(|shelf| &*shelf.id).collect();
        assert_eq!(
            shelf_ids,
            [
                "rec-0-0", "rec-0-1", "rec-2-0", "rec-2-1", "rec-4-0", "rec-4-1", "rec-6-0"
            ]
        );
    }
}
