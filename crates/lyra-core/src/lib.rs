//! Shared domain types and service contracts for Lyra.
//!
//! The three implementation crates meet here:
//! - `lyra-apple` implements [`Catalog`] against the Apple Music API (amp-api).
//! - `lyra-player` (`lyra_player::NativePlayback`) implements [`Playback`] in-process,
//!   performing FairPlay decryption and playing ALAC (lossless, up to 24-bit/192 kHz) or AAC
//!   directly over PipeWire/PulseAudio.
//! - `lyra-app` (the Rune UI) only talks to these traits, so it can run on [`mock`] data
//!   headlessly.
//!
//! Every call is blocking. The UI runs them on `rune::task::spawn` worker threads and pushes
//! results back with `AppHandle::update`.
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub mod downloads;
pub mod files;
pub mod mock;
mod mock_art;
pub mod net;
mod parametric_eq;
pub mod play;
pub mod proxy;
mod song_analysis;

pub use parametric_eq::*;
pub use song_analysis::{LOUDNESS_STEP, MusicalKey, SongAnalysis};

/// Gives a finished file its name, in place of any file that has it.
pub fn persist(file: tempfile::NamedTempFile, path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    file.persist(path).map_err(|e| e.error)?;
    // There `persist` fails while anything has the old file open; the standard library's rename
    // doesn't. `keep` takes off the mark of a temporary file.
    #[cfg(windows)]
    {
        let kept = file.into_temp_path().keep().map_err(|e| e.error)?;
        if let Err(e) = std::fs::rename(&kept, path) {
            let _ = std::fs::remove_file(kept);
            return Err(e);
        }
    }
    Ok(())
}

/// Desktop entry basename, window class and themed icon name (packaging/lyra.desktop).
pub const DESKTOP_ID: &str = "lyra";

// ── Credentials ──────────────────────────────────────────────────────────────

/// The web-player credential pair Apple Music API calls and [`Playback`] need.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Credentials {
    /// Developer JWT (`Authorization: Bearer …`), scraped from music.apple.com's JS bundle.
    pub developer_token: String,
    /// `media-user-token` cookie from a signed-in music.apple.com session. Empty = signed out
    /// (catalog and search still work; library, recommendations and playback do not).
    pub media_user_token: String,
    /// Two-letter storefront, e.g. "us", "in". Taken from the account when signed in.
    pub storefront: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("developer_token", &redact(&self.developer_token))
            .field("media_user_token", &redact(&self.media_user_token))
            .field("storefront", &self.storefront)
            .finish()
    }
}

fn redact(s: &str) -> &'static str {
    if s.is_empty() {
        "<empty>"
    } else {
        "<redacted>"
    }
}

impl Credentials {
    pub fn signed_in(&self) -> bool {
        !self.developer_token.is_empty() && !self.media_user_token.is_empty()
    }
}

// ── Catalog model ────────────────────────────────────────────────────────────

/// Apple artwork URL template, e.g. `https://…/{w}x{h}bb.jpg`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Artwork {
    pub url_template: String,
    pub width: u32,
    pub height: u32,
    /// Hex colours Apple ships with artwork ("bgColor", "textColor1".."textColor4"), no '#'.
    pub bg_color: Option<String>,
    pub text_color1: Option<String>,
    pub text_color2: Option<String>,
}

/// A resource whose silent animated cover loop can be requested from [`Catalog`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MotionTarget {
    Song(String),
    Artist(String),
    Playlist(String),
}

impl MotionTarget {
    pub fn id(&self) -> &str {
        match self {
            Self::Song(id) | Self::Artist(id) | Self::Playlist(id) => id,
        }
    }
}

/// The HLS master playlist of a resource's animated cover loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotionCover {
    pub master: String,
}

impl Artwork {
    /// Concrete URL for a square `px`-sized image.
    pub fn url(&self, px: u32) -> String {
        self.url_for_size(px, px)
    }

    /// Request an editorial crop in its original proportions.
    pub fn url_for_size(&self, width: u32, height: u32) -> String {
        use std::fmt::Write;

        let template = self.url_template.as_str();
        let bytes = template.as_bytes();
        let mut out = String::with_capacity(template.len() + 8);
        let mut i = 0;
        let mut seg_start = 0;
        while i + 2 < bytes.len() {
            if bytes[i] == b'{' && bytes[i + 2] == b'}' {
                match bytes[i + 1] {
                    b'w' | b'h' => {
                        out.push_str(&template[seg_start..i]);
                        let px = if bytes[i + 1] == b'w' { width } else { height };
                        let _ = write!(out, "{px}");
                        i += 3;
                        seg_start = i;
                        continue;
                    }
                    b'f' => {
                        out.push_str(&template[seg_start..i]);
                        out.push_str("jpg");
                        i += 3;
                        seg_start = i;
                        continue;
                    }
                    b'c' => {
                        out.push_str(&template[seg_start..i]);
                        out.push_str("bb");
                        i += 3;
                        seg_start = i;
                        continue;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        out.push_str(&template[seg_start..]);
        out
    }
}

/// Lossless/hi-res/Atmos flags Apple attaches to songs and albums (`audioTraits`).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioTraits {
    pub lossless: bool,
    pub hi_res_lossless: bool,
    pub atmos: bool,
    /// Apple's "Dolby Audio": a 5.1 mix that is not Atmos.
    #[serde(default)]
    pub dolby_audio: bool,
}

/// Whether an account has marked an artist or song as a favourite.
///
/// `Unknown` is distinct from `NotFavorite`: signed-out or failed hydration must not be
/// presented as an explicit “not favourite” answer.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum FavoriteState {
    #[default]
    Unknown,
    NotFavorite,
    Favorite,
}

impl FavoriteState {
    pub fn from_bool(favorite: bool) -> Self {
        if favorite {
            Self::Favorite
        } else {
            Self::NotFavorite
        }
    }

    pub fn from_option(value: Option<bool>) -> Self {
        value.map_or(Self::Unknown, Self::from_bool)
    }

    pub fn is_favorite(self) -> bool {
        self == Self::Favorite
    }

    pub fn is_known(self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PlaySource {
    Playlist(String),
    Station(String),
    Artist,
}

/// Availability in the storefront that returned this song. Old downloads predate this field.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Availability {
    #[default]
    Available,
    /// The expected date is in `Track::release_date`.
    Unreleased,
    Unavailable,
}

impl Track {
    pub fn playable(&self) -> bool {
        self.availability == Availability::Available
    }

    /// Whether Lyra can play it. It has no player for music videos.
    pub fn is_playable_song(&self) -> bool {
        self.playable() && !self.is_music_video
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Track {
    #[serde(default)]
    pub availability: Availability,
    /// Catalog adamId (passed to [`Playback::play`]). Library songs carry their catalog id
    /// here when Apple provides one.
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_id: Option<String>,
    /// Library identity retained alongside the playable catalog id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_id: Option<String>,
    /// Source of this queue entry. Manual additions do not inherit the previous source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PlaySource>,
    pub artist_id: Option<String>,
    pub duration_ms: u64,
    /// When this library song was added (`dateAdded`, ISO-8601). Apple sends it on
    /// library songs; catalog songs leave it empty. There is no server-side sort.
    #[serde(default)]
    pub date_added: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub explicit: bool,
    pub artwork: Option<Artwork>,
    pub traits: AudioTraits,
    pub is_music_video: bool,
    /// `composerName`, or the names on the `composers` relationship when that
    /// attribute is absent. Apple publishes no separate songwriter field.
    /// <https://developer.apple.com/documentation/applemusicapi/get-a-catalog-song>
    #[serde(default)]
    pub composer: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    /// The catalog resource's `library` relationship was non-empty, so this copy is
    /// already in the signed-in library. Library resources (`library-songs`) are too.
    /// <https://developer.apple.com/documentation/applemusicapi/song/relationships-data.dictionary>
    #[serde(default)]
    pub in_library: bool,
    /// Popular / top track on its album (Apple Music-style star marker).
    #[serde(default, skip_serializing_if = "is_false")]
    pub popular: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub artist_id: Option<String>,
    pub release_year: Option<u32>,
    /// Apple's `releaseDate`, usually `YYYY-MM-DD`.
    #[serde(default)]
    pub release_date: Option<String>,
    /// When this library album was added. Documented on library albums as `dateAdded`.
    #[serde(default)]
    pub date_added: Option<String>,
    pub genre: Option<String>,
    pub editorial_notes: Option<String>,
    pub copyright: Option<String>,
    pub artwork: Option<Artwork>,
    pub traits: AudioTraits,
    /// Empty when only a summary was fetched (search results, shelves).
    pub tracks: Vec<Track>,
    /// Album `contentRating` is `explicit`.
    #[serde(default)]
    pub explicit: bool,
    /// `relationships.library.data` was non-empty on the catalog album.
    /// <https://developer.apple.com/documentation/applemusicapi/album/relationships-data.dictionary>
    #[serde(default)]
    pub in_library: bool,
    /// Other albums by the same artist, excluding this one. Filled from the
    /// artist's album relationship, which is not an album view.
    #[serde(default)]
    pub more_by: Vec<Album>,
    /// `views=related-albums` — "You Might Also Like".
    /// <https://developer.apple.com/documentation/applemusicapi/albums/views-data.dictionary>
    #[serde(default)]
    pub related: Vec<Album>,
    /// `views=other-versions` — deluxe, remaster, and other editions.
    #[serde(default)]
    pub other_versions: Vec<Album>,
}

/// Fast first-paint payload returned by [`Catalog::album_summary`].
#[derive(Clone, Debug, Default)]
pub struct AlbumCore {
    pub album: Album,
    /// Remaining track pagination URL when an album has more than one page of tracks.
    pub extra_tracks_next: Option<String>,
    /// Linked catalog album ID when `album` came from a library album (`l.*`).
    pub catalog_id: Option<String>,
    /// True when secondary details (`more_by`, `related`, `other_versions`, popular marks,
    /// catalog enrichment, or remaining track pages) should follow asynchronously.
    pub needs_details: bool,
}

/// Secondary album enrichment returned asynchronously by [`Catalog::album_details`].
#[derive(Clone, Debug, Default)]
pub struct AlbumDetails {
    /// Full catalog album when enriching a library album (`l.*`) with catalog metadata.
    pub catalog_album: Option<Album>,
    /// Additional tracks beyond page 1 (for >100-track albums).
    pub extra_tracks: Vec<Track>,
    pub more_by: Vec<Album>,
    pub related: Vec<Album>,
    pub other_versions: Vec<Album>,
    /// Artist's top songs used to mark popular tracks on the album.
    pub top_songs: Vec<Track>,
    /// True when some enrichment failed transiently while the rest succeeded; keep the
    /// album's enrichment pending so reopening can retry.
    pub incomplete: bool,
}

impl Album {
    /// Full release date when Apple sent one, otherwise the year.
    pub fn release_label(&self) -> Option<String> {
        if let Some(date) = self.release_date.as_deref()
            && let Some(label) = format_release_date(date)
        {
            return Some(label);
        }
        self.release_year.map(|year| year.to_string())
    }
}

/// A date from Apple, of which the day or the month too can be missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseDate {
    pub year: u32,
    pub month: Option<u32>,
    pub day: Option<u32>,
}

impl ReleaseDate {
    pub fn parse(iso: &str) -> Option<Self> {
        let date = iso.trim().split('T').next()?.trim();
        let mut parts = date.split('-').map(str::parse::<u32>);
        let year = parts.next()?.ok()?;
        let month = parts.next().transpose().ok()?;
        let day = parts.next().transpose().ok()?;
        let fits = (1000..=2999).contains(&year)
            && month.is_none_or(|m| (1..=12).contains(&m))
            && day.is_none_or(|d| (1..=31).contains(&d))
            && parts.next().is_none();
        fits.then_some(Self { year, month, day })
    }
}

/// `2001-03-12` → `March 12, 2001`. Year-only and year-month dates stay shorter.
pub fn format_release_date(iso: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let ReleaseDate { year, month, day } = ReleaseDate::parse(iso)?;
    let Some(month) = month else {
        return Some(year.to_string());
    };
    let name = MONTHS[month as usize - 1];
    Some(match day {
        Some(day) => format!("{name} {day}, {year}"),
        None => format!("{name} {year}"),
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Playlist {
    pub id: String,
    pub title: String,
    pub curator: String,
    pub description: Option<String>,
    pub artwork: Option<Artwork>,
    pub is_library: bool,
    /// Catalog playlists report this through `relationships.library`. A library
    /// playlist (`p.` / `library-playlists`) is already in the library.
    #[serde(default)]
    pub in_library: bool,
    /// Apple's `canEdit`. False for editorial and smart playlists in the library.
    /// Missing on catalog playlists and on data saved before this field existed.
    #[serde(default)]
    pub can_edit: bool,
    /// Apple's `dateAdded` (`YYYY-MM-DDTHH:MM:SSZ` when the library sent one).
    /// Add to Playlist lists the newest first. Absent when the resource has none.
    #[serde(default)]
    pub date_added: Option<String>,
    /// Apple's own mark on the Favorite Songs playlist. Its title is in the account's language
    /// and its ID differs per account. Missing on data saved before this field existed.
    #[serde(default)]
    pub is_favorites: bool,
    /// Apple's `hasCatalog`: false means a library playlist has no catalog counterpart yet, so
    /// clients link it before pinning it. Missing when Apple did not report the field.
    #[serde(default)]
    pub has_catalog: Option<bool>,
    pub tracks: Vec<Track>,
}

/// A folder in the signed-in account's library playlist tree.
///
/// Folders are read-only in Lirel: Apple exposes their hierarchy through
/// `/v1/me/library/playlist-folders/{id}/children`, but no folder writes are made.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistFolder {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    /// Playlist IDs directly inside this folder, in Apple's order.
    #[serde(default)]
    pub playlists: Vec<String>,
}

/// Known account subscription state, preserving a missing/unreadable value separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountSubscription {
    /// Apple did not report a usable `meta.subscription.active` value.
    #[default]
    Unknown,
    Active,
    Inactive,
}

impl AccountSubscription {
    pub fn is_known(self) -> bool {
        self != Self::Unknown
    }

    pub fn is_active(self) -> bool {
        self == Self::Active
    }
}

/// Signed-in account details returned by Apple's account and social profile endpoints.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountProfile {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub subscription: AccountSubscription,
    #[serde(default)]
    pub storefront: Option<String>,
    #[serde(default)]
    pub avatar: Option<Artwork>,
}

/// Apple resource type used when replacing a library playlist's complete track list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlaylistTrackKind {
    Song,
    LibrarySong,
    MusicVideo,
    LibraryMusicVideo,
}

impl PlaylistTrackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Song => "songs",
            Self::LibrarySong => "library-songs",
            Self::MusicVideo => "music-videos",
            Self::LibraryMusicVideo => "library-music-videos",
        }
    }

    pub fn from_api(value: &str) -> Option<Self> {
        match value {
            "songs" => Some(Self::Song),
            "library-songs" => Some(Self::LibrarySong),
            "music-videos" => Some(Self::MusicVideo),
            "library-music-videos" => Some(Self::LibraryMusicVideo),
            _ => None,
        }
    }

    pub fn is_library(self) -> bool {
        matches!(self, Self::LibrarySong | Self::LibraryMusicVideo)
    }
}

/// Stable identity of one occurrence in a library playlist.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlaylistTrackRef {
    pub id: String,
    pub kind: PlaylistTrackKind,
}

impl PlaylistTrackRef {
    /// The resource reference used to rewrite existing playlist occurrences.
    ///
    /// Library occurrences keep their `i.*` resource ID (normally in [`Track::cloud_id`]) even
    /// when the playable catalog ID is [`Track::id`].
    pub fn from_track(track: &Track) -> Option<Self> {
        let cloud = track
            .cloud_id
            .as_deref()
            .map(str::trim)
            .filter(|id| id.starts_with("i.") && id.len() > 2);
        let id = cloud.unwrap_or_else(|| track.id.trim());
        if id.is_empty() {
            return None;
        }
        let library = id.starts_with("i.");
        let kind = match (library, track.is_music_video) {
            (true, true) => PlaylistTrackKind::LibraryMusicVideo,
            (true, false) => PlaylistTrackKind::LibrarySong,
            (false, true) => PlaylistTrackKind::MusicVideo,
            (false, false) => PlaylistTrackKind::Song,
        };
        Some(Self {
            id: id.to_string(),
            kind,
        })
    }

    pub fn from_tracks(tracks: &[Track]) -> Option<Vec<Self>> {
        tracks.iter().map(Self::from_track).collect()
    }
}

/// A full replacement is allowed only to reorder or remove existing occurrences.
pub fn playlist_rewrite_preserves_contents(
    expected: &[PlaylistTrackRef],
    desired: &[PlaylistTrackRef],
) -> bool {
    let mut remaining = std::collections::HashMap::new();
    for item in expected {
        *remaining.entry(item).or_insert(0usize) += 1;
    }
    for item in desired {
        let Some(count) = remaining.get_mut(item) else {
            return false;
        };
        if *count == 0 {
            return false;
        }
        *count -= 1;
    }
    true
}

/// Resource kind of an account library pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LibraryPinKind {
    Playlist,
    Song,
}

impl LibraryPinKind {
    /// The kind implied by Apple's library resource prefixes.
    pub fn from_id(id: &str) -> Option<Self> {
        let id = id.trim();
        if id.starts_with("i.") && id.len() > 2 {
            Some(Self::Song)
        } else if !id.is_empty() && !id.starts_with("i.") {
            Some(Self::Playlist)
        } else {
            None
        }
    }
}

/// One ordered pin on the signed-in Apple Music account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryPin {
    pub id: String,
    pub kind: LibraryPinKind,
    /// Apple's `positionUUID`, needed to move another pin after this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_uuid: Option<String>,
}

impl LibraryPin {
    pub fn new(id: impl Into<String>, kind: LibraryPinKind, position_uuid: Option<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            position_uuid,
        }
    }

    pub fn playlist_ids(pins: &[Self]) -> Vec<&str> {
        pins.iter()
            .filter(|pin| pin.kind == LibraryPinKind::Playlist)
            .map(|pin| pin.id.as_str())
            .collect()
    }

    pub fn song_ids(pins: &[Self]) -> Vec<&str> {
        pins.iter()
            .filter(|pin| pin.kind == LibraryPinKind::Song)
            .map(|pin| pin.id.as_str())
            .collect()
    }
}

impl Playlist {
    /// Whether this is Apple's Favorite Songs. Without Apple's mark, its English titles count.
    pub fn is_favorite_songs(&self) -> bool {
        (self.is_library && self.is_favorites) || self.looks_like_favorite_songs()
    }

    /// Whether this has the ID or an English title of Favorite Songs, whatever Apple's mark says.
    pub fn looks_like_favorite_songs(&self) -> bool {
        if !self.is_library {
            return false;
        }
        let title = self.title.trim();
        self.id == "p.favorites"
            || title.eq_ignore_ascii_case("Favorite Songs")
            || title.eq_ignore_ascii_case("Favourite Songs")
    }

    /// Apple's Favorite Songs among `playlists`: the one with Apple's mark, else with the ID that
    /// only it has, else with its title.
    pub fn find_favorite_songs(playlists: &[Playlist]) -> Option<&Playlist> {
        let mut library = playlists.iter().filter(|p| p.is_library);
        library
            .clone()
            .find(|p| p.is_favorites)
            .or_else(|| library.clone().find(|p| p.id == "p.favorites"))
            .or_else(|| library.find(|p| p.is_favorite_songs()))
    }
}

/// How Apple delivers a station (`playParams.format`).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum StationFormat {
    /// A sequence of songs (`"tracks"`).
    #[default]
    Tracks,
    /// A continuous broadcast (`"stream"`), including Apple Music live radio.
    Stream,
}

/// A catalog station. Live broadcasts are not a fixed song list.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Station {
    pub id: String,
    pub name: String,
    /// `editorialNotes.tagline`, or `.short` when there is no tagline.
    pub tagline: Option<String>,
    pub editorial_notes: Option<String>,
    pub artwork: Option<Artwork>,
    pub is_live: bool,
    pub format: StationFormat,
    pub url: Option<String>,
}

impl Station {
    /// Live radio and `format: "stream"` stations cannot be queued as songs.
    pub fn is_stream(&self) -> bool {
        self.is_live || self.format == StationFormat::Stream
    }
}

/// One station-genre grouping (`GET /v1/catalog/{storefront}/station-genres`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StationGenre {
    pub id: String,
    pub name: String,
    pub stations: Vec<Station>,
}

/// The Radio page: live radio, the personal station, recently played stations,
/// and station-genre groupings.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RadioHome {
    pub live: Vec<Station>,
    pub personal: Option<Station>,
    pub recent: Vec<Station>,
    pub genres: Vec<StationGenre>,
}

/// One page of songs for a track-format station.
///
/// Apple's next-tracks response has no offset and no `next` link. Each fetch is
/// the following page, and `has_more` is true when `tracks` is non-empty. The
/// `offset` argument on [`Catalog::station_tracks`] is only how the mock slices
/// its finite list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StationTracks {
    pub tracks: Vec<Track>,
    /// Another page exists after this one.
    pub has_more: bool,
}

/// What the user was playing from when AutoPlay starts. Apple builds the station from this as
/// well as from the songs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoplayContainer {
    pub id: String,
    /// Apple's resource type, such as `albums` or `library-playlists`. `None` for a song played
    /// on its own, where `id` is the song.
    pub kind: Option<&'static str>,
}

impl Artist {
    /// Whether this is the catalog artist `id`. A library artist has an id of its own.
    pub fn is_catalog(&self, id: &str) -> bool {
        self.id == id || self.catalog_id.as_deref() == Some(id)
    }

    /// The catalog artist ID suitable for account favorites.
    ///
    /// Matches the app's resolution rules for what can be proven from this artist alone:
    /// a verified non-library `catalog_id`, a direct catalog ID, or a unanimous catalog ID
    /// inferred from matching albums/top songs. Ambiguous evidence is never guessed.
    pub fn favorite_catalog_id(&self) -> Option<&str> {
        fn catalog_id(id: &str) -> Option<&str> {
            let id = id.trim();
            (!id.is_empty() && !id.starts_with("r.")).then_some(id)
        }
        if let Some(id) = self.catalog_id.as_deref().and_then(catalog_id) {
            return Some(id);
        }
        if let Some(id) = catalog_id(&self.id) {
            return Some(id);
        }
        let mut unique: Option<&str> = None;
        for (name, id) in self
            .albums
            .iter()
            .map(|album| (album.artist.as_str(), album.artist_id.as_deref()))
            .chain(
                self.top_songs
                    .iter()
                    .map(|song| (song.artist.as_str(), song.artist_id.as_deref())),
            )
        {
            let name = name.trim();
            if name.is_empty() || !name.eq_ignore_ascii_case(self.name.trim()) {
                continue;
            }
            let Some(id) = id.and_then(catalog_id) else {
                continue;
            };
            match unique {
                None => unique = Some(id),
                Some(previous) if previous == id => {}
                Some(_) => return None,
            }
        }
        unique
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Artist {
    pub id: String,
    /// Numeric catalog artist ID when `id` is a library-scoped `r.*` ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<String>,
    /// Apple's `inFavorites` account mark, when the signed-in request returned it.
    #[serde(default)]
    pub favorite: FavoriteState,
    pub name: String,
    pub genre: Option<String>,
    pub bio: Option<String>,
    pub artwork: Option<Artwork>,
    pub top_songs: Vec<Track>,
    pub albums: Vec<Album>,
    /// Only the quick summary (name, pictures, Top Songs) has arrived so far.
    #[serde(skip)]
    pub partial: bool,
    /// Every `genreNames` entry. `genre` stays the first one, for shelves.
    #[serde(default)]
    pub genres: Vec<String>,
    /// Hometown. Requested as an attribute extension (`origin`); the public
    /// artist attributes object does not list it.
    #[serde(default)]
    pub origin: Option<String>,
    /// `bornOrFormed`, as Apple sent it (a year or a date).
    #[serde(default)]
    pub born_or_formed: Option<String>,
    /// `isGroup`. A group is "Formed"; a person is "Born".
    #[serde(default)]
    pub is_group: bool,
    /// Wide editorial crop (`bannerUber` and the other banner keys). The hero
    /// uses this and falls back to [`Artist::artwork`].
    #[serde(default)]
    pub banner: Option<Artwork>,
    /// `views=latest-release`. Boxed so an [`Item::Artist`](Item) stays near the
    /// size of the other shelf variants.
    #[serde(default)]
    pub latest_release: Option<Box<Album>>,
    /// `views=singles`.
    #[serde(default)]
    pub singles: Vec<Album>,
    /// `views=compilation-albums`.
    #[serde(default)]
    pub compilations: Vec<Album>,
    /// `views=appears-on-albums`.
    #[serde(default)]
    pub appears_on: Vec<Album>,
    /// `views=featured-playlists`.
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    /// `views=top-music-videos`, or `featured-music-videos` when that list is empty.
    /// Tiles are marked Video; nothing here is played back as video.
    #[serde(default)]
    pub music_videos: Vec<Track>,
    /// `views=similar-artists`. Summaries only: nested shelves stay empty.
    #[serde(default)]
    pub similar_artists: Vec<Artist>,
}

/// Anything a shelf, grid or search section can show.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Item {
    Track(Track),
    Album(Album),
    Playlist(Playlist),
    Artist(Artist),
    Station(Station),
}

impl Item {
    pub fn id(&self) -> &str {
        match self {
            Item::Track(t) => &t.id,
            Item::Album(a) => &a.id,
            Item::Playlist(p) => &p.id,
            Item::Artist(a) => &a.id,
            Item::Station(s) => &s.id,
        }
    }
    pub fn title(&self) -> &str {
        match self {
            Item::Track(t) => &t.title,
            Item::Album(a) => &a.title,
            Item::Playlist(p) => &p.title,
            Item::Artist(a) => &a.name,
            Item::Station(s) => &s.name,
        }
    }
    pub fn subtitle(&self) -> &str {
        match self {
            Item::Track(t) => &t.artist,
            Item::Album(a) => &a.artist,
            Item::Playlist(p) => &p.curator,
            Item::Artist(a) => a.genre.as_deref().unwrap_or("Artist"),
            Item::Station(s) => {
                s.tagline
                    .as_deref()
                    .unwrap_or(if s.is_live { "Live Radio" } else { "Station" })
            }
        }
    }
    pub fn artwork(&self) -> Option<&Artwork> {
        match self {
            Item::Track(t) => t.artwork.as_ref(),
            Item::Album(a) => a.artwork.as_ref(),
            Item::Playlist(p) => p.artwork.as_ref(),
            Item::Artist(a) => a.artwork.as_ref(),
            Item::Station(s) => s.artwork.as_ref(),
        }
    }
}

/// A titled row on Home / Browse ("Made for You", "Recently Played", …).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Shelf {
    pub id: String,
    pub title: String,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SearchResults {
    pub top: Vec<Item>,
    pub songs: Vec<Track>,
    /// Catalog music videos. They stay apart from `songs` and are never queued as audio.
    #[serde(default)]
    pub music_videos: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub stations: Vec<Station>,
}

/// A catalog genre (`GET /v1/catalog/{storefront}/genres`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Genre {
    pub id: String,
    pub name: String,
    /// `attributes.parentId`. Music's children are the Browse category tiles.
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub parent_name: Option<String>,
}

/// A genre page: the genre resource plus charts filtered by that genre.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct GenreDetail {
    pub genre: Genre,
    pub shelves: Vec<Shelf>,
}

/// New / Browse: top charts and the genre categories that open a genre page.
///
/// Apple documents charts and genres. It does not document a new-releases
/// collection, so "new" is the charts response (songs, albums, playlist charts)
/// together with those genres. Playlist charts are the editorial playlists.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct BrowseHome {
    pub charts: Vec<Shelf>,
    pub genres: Vec<Genre>,
}

/// Live search dropdown: typed terms, plus top-result resources to open or play.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SearchSuggestions {
    pub terms: Vec<String>,
    pub top: Vec<Item>,
}

/// Time-synced lyrics (TTML from Apple).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Hash)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    pub synced: bool,
    /// How much later the song starts in its Dolby Atmos mix, which can have another intro.
    #[serde(default)]
    pub atmos_offset_ms: i64,
}

/// One displayed line. A line with no text is an instrumental break. `words` is empty when the source has no word or syllable times.
/// When it is non-empty, concatenating each [`LyricWord::text`] reproduces `text`, spaces included.
/// `agent` is the TTML `ttm:agent` id, so a duet can sit on opposite sides.
///
/// Lines are in the order of their `start_ms`, except that a backing vocal stays beside the
/// line it accompanies. Lines can overlap: singers answer each other before the last word ends.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Hash)]
pub struct LyricLine {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    /// Per-word or per-syllable timings. Empty for lines with no word-level timing.
    #[serde(default)]
    pub words: Vec<LyricWord>,
    /// Singer id from `ttm:agent`. Empty when the line names nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// A harmony or ad-lib sung with the line beside it
    /// (`ttm:role="x-bg"` / `itunes:vocal="background"`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub background: bool,
    /// How the line sounds, in the script of the listener's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pronunciation: Option<LyricText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
}

/// A line's text and word times, as in [`LyricLine`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Hash)]
pub struct LyricText {
    pub text: String,
    #[serde(default)]
    pub words: Vec<LyricWord>,
}

/// A timed slice of a [`LyricLine`]. `text` keeps the spacing needed to rebuild the line.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Hash)]
pub struct LyricWord {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

fn is_false(v: &bool) -> bool {
    !*v
}

// ── Playback model ───────────────────────────────────────────────────────────

/// What the user asks for. [`Playback`] falls back (ALAC → AAC) when lossless is unavailable.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum QualityPref {
    /// AAC 256 kbps.
    High,
    /// ALAC capped at 24-bit/48 kHz.
    #[default]
    Lossless,
    /// ALAC up to 24-bit/192 kHz.
    HiResLossless,
}

/// How Dolby Atmos renders to a 2-channel stereo output (headphones or speakers).
///
/// Multichannel PipeWire sinks (5.1 / 7.1) always receive discrete surround channels.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum SpatialMode {
    /// Virtual 7.1.4 binaural HRTF on headphones, Bluetooth, and USB DACs; standard stereo downmix on speakers.
    #[default]
    Auto,
    /// Always render virtual 7.1.4 binaural HRTF on 2-channel outputs.
    On,
    /// Standard stereo downmix on 2-channel outputs.
    Off,
}

/// Requested streaming quality, Dolby Atmos, and binaural Spatial Audio preference.
///
/// When `dolby_atmos` is true, [`Playback`] prefers the Dolby Atmos (`ec-3`) rendition, or the
/// Dolby Audio (`ac-3`) one of songs that have that instead. It falls back to `quality` (and
/// then AAC) for tracks with neither.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct PlaybackPref {
    pub quality: QualityPref,
    #[serde(default)]
    pub bit_perfect: bool,
    #[serde(default)]
    pub dolby_atmos: bool,
    #[serde(default)]
    pub spatial: SpatialMode,
    /// Ask for Dolby Atmos only while it plays in surround or as binaural Spatial Audio.
    #[serde(default)]
    pub spatial_only: bool,
    /// On 2-channel spatial outputs, play Apple's pre-rendered binaural AAC-LC headphone
    /// spatial mix instead of decoding Dolby Atmos and rendering HRTF locally. Ignored with
    /// Spatial Audio off, bit-perfect output, and on multichannel surround outputs.
    #[serde(default, alias = "prefer_binaural", alias = "binaural_atmos")]
    pub apple_binaural: bool,
    /// Leave out Dolby Audio, which the output would only mix to stereo: there is no binaural
    /// rendering of it. Set by [`Self::for_output`].
    #[serde(skip)]
    pub skip_dolby_audio: bool,
}

impl PlaybackPref {
    pub const fn new(quality: QualityPref, dolby_atmos: bool) -> Self {
        Self {
            quality,
            bit_perfect: false,
            dolby_atmos,
            spatial: SpatialMode::Auto,
            spatial_only: false,
            apple_binaural: false,
            skip_dolby_audio: false,
        }
    }

    pub const fn with_spatial(
        quality: QualityPref,
        dolby_atmos: bool,
        spatial: SpatialMode,
    ) -> Self {
        Self {
            quality,
            bit_perfect: false,
            dolby_atmos,
            spatial,
            spatial_only: false,
            apple_binaural: false,
            skip_dolby_audio: false,
        }
    }

    /// Prefer Apple's pre-rendered binaural AAC-LC headphone spatial mix when eligible.
    pub const fn with_apple_binaural(mut self, enabled: bool) -> Self {
        self.apple_binaural = enabled && !self.bit_perfect;
        self
    }

    /// Alias for [`Self::with_apple_binaural`].
    pub const fn with_binaural(self, enabled: bool) -> Self {
        self.with_apple_binaural(enabled)
    }

    /// Alias for [`Self::with_apple_binaural`].
    pub const fn with_pre_rendered_binaural(self, enabled: bool) -> Self {
        self.with_apple_binaural(enabled)
    }

    /// Whether this preference asks for Apple's pre-rendered binaural headphone mix.
    pub const fn wants_apple_binaural(self) -> bool {
        self.apple_binaural
            && self.dolby_atmos
            && !self.bit_perfect
            && !matches!(self.spatial, SpatialMode::Off)
    }

    /// Use the unprocessed stereo rendition at its native PCM format.
    pub const fn with_bit_perfect(mut self, enabled: bool) -> Self {
        self.bit_perfect = enabled;
        if enabled {
            self.dolby_atmos = false;
            self.spatial = SpatialMode::Off;
            self.spatial_only = false;
            self.apple_binaural = false;
        }
        self
    }

    /// Whether what to ask for depends on the output.
    pub const fn needs_output(self) -> bool {
        self.wants_apple_binaural() || (self.dolby_atmos && self.spatial_only)
    }

    /// What to ask for on an output. It plays Atmos in `surround`, as binaural Spatial Audio
    /// (then only `spatial`), or only mixes it to stereo.
    pub const fn for_output(mut self, spatial: bool, surround: bool) -> Self {
        self.dolby_atmos &= spatial || !self.spatial_only;
        self.skip_dolby_audio = self.dolby_atmos && self.spatial_only && !surround;
        self.apple_binaural &= self.dolby_atmos
            && !self.bit_perfect
            && !matches!(self.spatial, SpatialMode::Off)
            && spatial
            && !surround;
        self.spatial_only = false;
        self
    }

    /// Whether this preference asks for a rendition above plain stereo AAC (lossless or Atmos).
    pub const fn wants_enhanced(self) -> bool {
        self.dolby_atmos || !matches!(self.quality, QualityPref::High)
    }
}

impl From<QualityPref> for PlaybackPref {
    fn from(quality: QualityPref) -> Self {
        Self::new(quality, false)
    }
}

/// Whether an ID names a song in the user's library instead of the catalog.
pub fn is_library_song_id(id: &str) -> bool {
    id.starts_with("i.")
}

/// What actually plays, for the quality badge.
///
/// This describes the source stream's native quality. A mixed-rate transition on shared output
/// may send that track's PCM converted to the active output rate while the badge still reports
/// the track's own format.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamQuality {
    /// "alac", "aac", "atmos", "dolby-audio", …
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    /// Output channel count when known (e.g. 2 for stereo, 6 for 5.1, 8 for 7.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    /// True when the sound is binaural for headphones: Dolby Atmos rendered through a 3D
    /// HRTF locally, or Apple's pre-rendered binaural AAC-LC headphone mix.
    #[serde(default, skip_serializing_if = "is_false")]
    pub spatial: bool,
}

impl StreamQuality {
    pub fn is_lossless(&self) -> bool {
        self.codec.eq_ignore_ascii_case("alac")
    }
    pub fn is_atmos(&self) -> bool {
        self.codec.eq_ignore_ascii_case("atmos") || self.codec.to_ascii_lowercase().contains("ec-3")
    }
    /// Apple's "Dolby Audio" (AC-3 5.1).
    pub fn is_dolby_audio(&self) -> bool {
        self.codec.eq_ignore_ascii_case("dolby-audio")
    }
    /// Whether this is a song's Dolby mix, not the stereo one.
    pub fn is_dolby(&self) -> bool {
        self.is_atmos() || self.is_dolby_audio()
    }
    /// Whether this is Apple's pre-rendered binaural AAC-LC headphone mix.
    pub fn is_binaural(&self) -> bool {
        self.spatial && self.codec.eq_ignore_ascii_case("aac")
    }
    /// Short human label for [`Self::channels`], e.g. `"5.1"`, `"7.1"`, `"Stereo"`,
    /// `"Binaural"`, `"Atmos → Stereo"`, or `"7.1.4 → Binaural"`.
    pub fn channels_label(&self) -> Option<&'static str> {
        if self.is_atmos() {
            if self.spatial {
                return Some("7.1.4 → Binaural");
            }
            return match self.channels {
                Some(2) => Some("Atmos → Stereo"),
                Some(6) => Some("5.1"),
                Some(8) => Some("7.1"),
                _ => None,
            };
        }
        if self.is_dolby_audio() && self.channels == Some(2) {
            return Some("Dolby Audio → Stereo");
        }
        if self.is_binaural() {
            return Some("Binaural");
        }
        match self.channels {
            Some(1) => Some("Mono"),
            Some(2) => Some("Stereo"),
            Some(6) => Some("5.1"),
            Some(8) => Some("7.1"),
            _ => None,
        }
    }
    /// e.g. "24-bit/192 kHz ALAC", "256 kbps AAC", "Dolby Atmos Spatial", or "Dolby Atmos 5.1".
    pub fn label(&self) -> String {
        if self.is_atmos() {
            if self.spatial {
                return "Dolby Atmos Spatial".into();
            }
            return match self.channels {
                Some(6) => "Dolby Atmos 5.1".into(),
                Some(8) => "Dolby Atmos 7.1".into(),
                _ => "Dolby Atmos".into(),
            };
        }
        if self.is_dolby_audio() {
            return match self.channels {
                Some(6) => "Dolby Audio 5.1".into(),
                _ => "Dolby Audio".into(),
            };
        }
        use std::fmt::Write;

        let mut out = String::with_capacity(24 + self.codec.len());
        match (self.bit_depth, self.sample_rate, self.bitrate_kbps) {
            (Some(b), Some(r), _) => {
                let khz = r as f64 / 1000.0;
                if khz.fract() == 0.0 {
                    let _ = write!(out, "{b}-bit/{khz:.0} kHz ");
                } else {
                    let _ = write!(out, "{b}-bit/{khz:.1} kHz ");
                }
            }
            (_, _, Some(k)) => {
                let _ = write!(out, "{k} kbps ");
            }
            _ => {}
        }
        for ch in self.codec.chars() {
            if ch.is_ascii() {
                out.push(ch.to_ascii_uppercase());
            } else {
                out.extend(ch.to_uppercase());
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayerState {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    Ended,
    Error,
}

/// Minimum crossfade duration in seconds.
pub const MIN_CROSSFADE_SECS: f32 = 1.0;
/// Maximum crossfade duration in seconds.
pub const MAX_CROSSFADE_SECS: f32 = 12.0;
/// Default crossfade duration in seconds.
pub const DEFAULT_CROSSFADE_SECS: f32 = 4.0;

fn default_true() -> bool {
    true
}

/// How playback transitions from one track to the next.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum TransitionMode {
    /// Bit-exact gapless playback with zero silent frames between consecutive tracks.
    #[default]
    Gapless,
    /// Equal-power crossfade over `secs` seconds (clamped to `1.0..=12.0`).
    Crossfade {
        secs: f32,
        /// Keep sequential tracks from the same album gapless instead of crossfading.
        #[serde(default = "default_true")]
        preserve_albums: bool,
    },
    /// Energy- and beat-aware adaptive transition with smooth low-end blending.
    AutoMix,
}

impl TransitionMode {
    /// Clamps a crossfade length in seconds into [`MIN_CROSSFADE_SECS..=MAX_CROSSFADE_SECS`],
    /// replacing non-finite values with [`DEFAULT_CROSSFADE_SECS`].
    pub fn clamp_crossfade_secs(secs: f32) -> f32 {
        if secs.is_finite() {
            secs.clamp(MIN_CROSSFADE_SECS, MAX_CROSSFADE_SECS)
        } else {
            DEFAULT_CROSSFADE_SECS
        }
    }

    /// Constructs a normalized [`Self::Crossfade`] variant.
    pub fn crossfade(secs: f32, preserve_albums: bool) -> Self {
        Self::Crossfade {
            secs: Self::clamp_crossfade_secs(secs),
            preserve_albums,
        }
    }

    /// Returns a copy with any crossfade duration sanitized and clamped into valid bounds.
    pub fn normalized(self) -> Self {
        match self {
            Self::Crossfade {
                secs,
                preserve_albums,
            } => Self::Crossfade {
                secs: Self::clamp_crossfade_secs(secs),
                preserve_albums,
            },
            other => other,
        }
    }

    /// How long before the end of a song, in seconds, this mode may already start the next one.
    pub fn effective_window_secs(self) -> f32 {
        match self {
            Self::Gapless => 0.0,
            Self::Crossfade { secs, .. } => Self::clamp_crossfade_secs(secs),
            Self::AutoMix => 50.0,
        }
    }

    /// Short human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Gapless => "Gapless",
            Self::Crossfade { .. } => "Crossfade",
            Self::AutoMix => "AutoMix",
        }
    }
}

/// Default integrated loudness target in LUFS (Apple Music Sound Check / streaming reference).
pub const DEFAULT_TARGET_LUFS: f32 = -16.0;
/// Minimum configurable loudness normalisation target in LUFS.
pub const MIN_TARGET_LUFS: f32 = -23.0;
/// Maximum configurable loudness normalisation target in LUFS.
pub const MAX_TARGET_LUFS: f32 = -11.0;

fn default_target_lufs() -> f32 {
    DEFAULT_TARGET_LUFS
}

/// Sound Check / EBU R128 loudness normalisation settings.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LoudnessSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Target integrated loudness in LUFS (default -16.0, clamped to -23.0..=-11.0).
    #[serde(default = "default_target_lufs")]
    pub target_lufs: f32,
}

impl Default for LoudnessSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            target_lufs: DEFAULT_TARGET_LUFS,
        }
    }
}

impl LoudnessSettings {
    /// Clamps a target loudness in LUFS into [`MIN_TARGET_LUFS..=MAX_TARGET_LUFS`],
    /// replacing non-finite values with [`DEFAULT_TARGET_LUFS`].
    pub fn clamp_target_lufs(lufs: f32) -> f32 {
        if lufs.is_finite() {
            lufs.clamp(MIN_TARGET_LUFS, MAX_TARGET_LUFS)
        } else {
            DEFAULT_TARGET_LUFS
        }
    }

    /// Returns a copy with `target_lufs` sanitized and clamped into valid bounds.
    pub fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            target_lufs: Self::clamp_target_lufs(self.target_lufs),
        }
    }
}

/// Default residual vocal level in Sing-Along mode (15%).
pub const DEFAULT_VOCAL_LEVEL: f32 = 0.15;

fn default_vocal_level() -> f32 {
    DEFAULT_VOCAL_LEVEL
}

/// Real-time stereo vocal reduction ("Sing-Along") settings.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SingAlongSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Residual vocal level in 0.0..=1.0 (0.0 = maximum reduction, 1.0 = full vocals; default 0.15).
    #[serde(default = "default_vocal_level")]
    pub vocal_level: f32,
}

impl Default for SingAlongSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            vocal_level: DEFAULT_VOCAL_LEVEL,
        }
    }
}

impl SingAlongSettings {
    /// Clamps a residual vocal level into `0.0..=1.0`, replacing non-finite values
    /// with [`DEFAULT_VOCAL_LEVEL`].
    pub fn clamp_vocal_level(level: f32) -> f32 {
        if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            DEFAULT_VOCAL_LEVEL
        }
    }

    /// Returns a copy with `vocal_level` sanitized and clamped into valid bounds.
    pub fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            vocal_level: Self::clamp_vocal_level(self.vocal_level),
        }
    }
}

/// Two songs being heard at once while one mixes into the next. Absent for a gapless join.
#[derive(Clone, Debug, PartialEq)]
pub struct Blend {
    pub from_id: String,
    pub to_id: String,
    /// The transition that made the overlap: Crossfade or AutoMix.
    pub mode: TransitionMode,
    /// How much of the overlap has played, and how long it is.
    pub elapsed: Duration,
    pub length: Duration,
    /// The incoming song is the active track once [`PlayerStatus::transition_seq`] reaches this,
    /// which is halfway through the overlap. Tells the sides apart when both ids are the same.
    pub transition_seq: u64,
}

impl Blend {
    /// How far the overlap has played, `0.0..=1.0`.
    pub fn progress(&self) -> f32 {
        if self.length.is_zero() {
            return 1.0;
        }
        (self.elapsed.as_secs_f64() / self.length.as_secs_f64()).min(1.0) as f32
    }
}

/// Polled transport state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerStatus {
    pub state: PlayerState,
    /// Description of the lost output while paused by a disconnect.
    pub disconnected_output: Option<String>,
    /// The device that bit-perfect sound is on, once it is there.
    pub output: Option<String>,
    pub position: Duration,
    pub duration: Duration,
    pub quality: Option<StreamQuality>,
    /// Sample rate the active stream is actually rendered at. This can differ from
    /// `quality.sample_rate`, which keeps describing the source stream, when a mixed-rate
    /// transition converts incoming playback to the active output rate.
    pub render_sample_rate: Option<u32>,
    /// Track ID currently playing in the backend (updates on seamless transitions).
    pub track_id: Option<String>,
    /// Monotonic counter incremented on every seamless engine track transition (handles `A -> A`
    /// repeats and duplicate-ID consecutive tracks where `track_id` does not change).
    pub transition_seq: u64,
    /// The overlap being heard right now, if any. Its progress stands still while paused.
    pub blend: Option<Blend>,
    /// True when Sing-Along vocal reduction is enabled by the user but bypassed by the audio
    /// engine for the active track (e.g. mono or unsupported channel layout).
    pub sing_along_bypassed: bool,
    /// Why the song stopped, with [`PlayerState::Error`].
    pub failure: Option<Failure>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The song did not arrive any further.
    Connection,
    /// Anything else, as a text for the user.
    Other(String),
}

/// FairPlay/lossless readiness, from the native playback stack's DRM status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LosslessStatus {
    /// FairPlay libraries present and the DRM backend compiled in.
    pub available: bool,
    /// Signed in to the DRM layer (Settings → "Enable Lossless").
    pub active: bool,
    /// A saved account is signed in and its audio session is still starting.
    pub restoring: bool,
    /// Apple no longer accepts the saved session: the user has to sign in again to play music.
    pub session_expired: bool,
    pub detail: String,
}

/// Result of a DRM sign-in attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrmAuthStep {
    Done,
    /// A six-digit code was sent to the user's Apple devices; call `drm_submit_code`.
    NeedsCode,
    /// The code was rejected, or the wait for it expired. Stay on the code step;
    /// `drm_resend_code` asks for another without the password.
    CodeRetry {
        expired: bool,
    },
    Failed(String),
}

/// The amp-api credential of the account signed in through the DRM layer
/// (`Playback::drm_sign_in`). One Apple ID sign-in then serves library and lossless alike.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DrmAccount {
    /// Media-User-Token the DRM sign-in obtained. Goes in `Credentials::media_user_token`.
    pub media_user_token: String,
    /// Numeric storefront ID ("143441"), not the two-letter code amp-api paths take.
    pub storefront_id: String,
}

impl std::fmt::Debug for DrmAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrmAccount")
            .field("media_user_token", &redact(&self.media_user_token))
            .field("storefront_id", &self.storefront_id)
            .finish()
    }
}

// ── Contracts ────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not signed in")]
    Unauthorized,
    /// The signed-in developer token and media-user token were rejected or are past `exp`.
    /// Callers drop that pair once and ask the user to sign in again. The DRM session is
    /// separate and is not cleared by this error.
    #[error("Your Apple Music session expired. Sign in again.")]
    SessionExpired,
    #[error("The requested item could not be found.")]
    NotFound,
    /// The playlist is not editable or is managed by Apple.
    #[error("This playlist can’t be changed.")]
    ReadOnly,
    /// The playlist differs from the snapshot the user acted on.
    #[error("This playlist changed on another device. It has been reloaded.")]
    Conflict,
    /// A list could not be read completely, so no replacement was attempted.
    #[error("The list couldn’t be checked completely, so nothing was changed.")]
    Incomplete,
    /// Apple accepted an asynchronous write but a fresh read did not confirm it yet.
    #[error("Apple Music hasn’t confirmed this change yet.")]
    NotConfirmed,
    #[error("This song is unavailable.")]
    SongUnavailable,
    #[error("{}", downloads::KEY_MESSAGE)]
    DownloadKey,
    #[error("network: {0}")]
    Network(String),
    #[error("{0}")]
    Engine(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// What actually happened when creating a library playlist.
///
/// A server may create the playlist before its tracks are attached. Callers can therefore
/// preserve the known playlist and reconcile its tracks instead of reporting a total failure
/// and inviting a duplicate create.
#[derive(Debug)]
pub enum CreatePlaylistOutcome {
    /// The playlist and all requested tracks were created successfully.
    Complete(Playlist),
    /// The playlist exists on the server, but its tracks were not added or could not be
    /// confirmed. Callers should preserve and reconcile this playlist, never recreate it.
    TracksIncomplete { playlist: Playlist, error: Error },
    /// The server accepted the create request (2xx) but its response could not be read, so
    /// the playlist may exist without a known id. Callers should refresh instead of resubmitting.
    ResponseUnreadable(Error),
}

/// One catalog resource `POST /v1/me/library` can add.
///
/// Apple documents songs, albums, playlists, and music videos. Artists are not
/// in that list.
/// <https://developer.apple.com/documentation/applemusicapi/add-a-resource-to-a-library>
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryAdd {
    Song,
    Album,
    Playlist,
    MusicVideo,
}

/// Cancellation for a live search that a newer query or Enter replaced. A catalog may stop
/// retrying once it is cancelled; the caller drops the answer.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Apple Music catalog + library. Implemented by `lyra_apple::AppleMusic`.
pub trait Catalog: Send + Sync {
    fn home(&self) -> Result<Vec<Shelf>>;
    fn search(&self, query: &str) -> Result<SearchResults>;
    /// [`Catalog::search`] that stops retrying when `cancel` is set. The default ignores it.
    fn search_cancellable(&self, query: &str, cancel: &CancelToken) -> Result<SearchResults> {
        let _ = cancel;
        self.search(query)
    }
    /// Live suggestions while typing. Terms only; [`Catalog::suggest`] adds top results.
    fn suggestions(&self, query: &str) -> Result<Vec<String>>;
    /// `GET /v1/catalog/{storefront}/search/suggestions` with `kinds=terms,topResults`.
    /// Terms fill the query. Top results open the album, artist, or playlist, or play the song.
    fn suggest(&self, query: &str) -> Result<SearchSuggestions> {
        Ok(SearchSuggestions {
            terms: self.suggestions(query)?,
            top: Vec::new(),
        })
    }
    /// `GET /v1/catalog/{storefront}/genres`. Top-level music categories.
    fn genres(&self) -> Result<Vec<Genre>> {
        Ok(Vec::new())
    }
    /// `GET /v1/catalog/{storefront}/genres/{id}` and
    /// `GET /v1/catalog/{storefront}/charts?types=songs,albums,playlists&genre={id}`.
    fn genre(&self, id: &str) -> Result<GenreDetail> {
        let _ = id;
        Err(Error::NotFound)
    }
    /// `GET /v1/catalog/{storefront}/charts?types=songs,albums,playlists` plus [`Catalog::genres`].
    /// No documented new-releases route; chart shelves and genres are the page.
    fn browse(&self) -> Result<BrowseHome> {
        Ok(BrowseHome::default())
    }
    fn album(&self, id: &str) -> Result<Album>;
    /// Whether [`Catalog::album_summary`] returns a fast 1-RTT core payload separate from
    /// secondary enrichment (`more_by`, `related`, `other_versions`, popular marks, extra pages).
    fn splits_album_summary(&self) -> bool {
        false
    }
    /// Fast 1-RTT album core (metadata + page 1 tracks, plus any already-cached artist context).
    fn album_summary(&self, id: &str) -> Result<AlbumCore> {
        Ok(AlbumCore {
            album: self.album(id)?,
            extra_tracks_next: None,
            catalog_id: None,
            needs_details: false,
        })
    }
    /// Secondary album details fetched asynchronously after [`Catalog::album_summary`].
    fn album_details(&self, _id: &str, _core: &AlbumCore) -> Result<AlbumDetails> {
        Ok(AlbumDetails::default())
    }
    fn playlist(&self, id: &str) -> Result<Playlist>;
    /// An artist with every album.
    fn artist(&self, id: &str) -> Result<Artist>;
    /// Whether [`Catalog::artist_summary`] has a quick separate request for the artist page.
    fn splits_artist_summary(&self) -> bool {
        false
    }
    /// The quick first answer for an artist page: name, pictures and Top Songs. A catalog
    /// without a quick request answers with its full artist.
    fn artist_summary(&self, id: &str) -> Result<Option<Artist>> {
        Ok(Some(self.artist(id)?))
    }
    /// Full Top Songs list for an artist (used when expanding Top Songs on an artist page).
    fn artist_top_songs(&self, _id: &str) -> Result<Vec<Track>> {
        Ok(Vec::new())
    }
    fn lyrics(&self, track_id: &str) -> Result<Lyrics>;
    /// The HLS master playlist of a resource's moving cover, when Apple publishes one.
    /// Songs use their album's editorial video; artists and catalog playlists request
    /// `editorialVideo` from their catalog resource.
    fn motion_cover(&self, _target: &MotionTarget) -> Result<Option<MotionCover>> {
        Ok(None)
    }
    fn library_playlists(&self) -> Result<Vec<Playlist>>;
    fn library_albums(&self) -> Result<Vec<Album>>;
    fn library_songs(&self, offset: usize) -> Result<Vec<Track>>;
    /// Every library song, handed over a page at a time as the pages arrive, so a list can
    /// show the first songs before the last ones load. Stops when `on_page` returns `false`.
    fn library_songs_paged(&self, on_page: &mut dyn FnMut(Vec<Track>) -> bool) -> Result<()> {
        let mut offset = 0;
        loop {
            let page = self.library_songs(offset)?;
            offset += page.len();
            if page.is_empty() || !on_page(page) {
                return Ok(());
            }
        }
    }
    /// `GET /v1/me/recent/played`.
    fn recently_played(&self) -> Result<Vec<Item>>;
    /// `GET /v1/me/library/recently-added`. This is the Library "Recently Added" list,
    /// not play history.
    fn recently_added(&self) -> Result<Vec<Item>>;
    /// `POST /v1/me/library?ids[songs|albums|playlists|music-videos]=…`.
    ///
    /// A 202 Accepted is success. The public API has no remove-from-library call.
    /// `DELETE /v1/me/library/playlists/{id}` deletes a library playlist; it does
    /// not take a song, album, or music video back out.
    /// <https://developer.apple.com/documentation/applemusicapi/add-a-resource-to-a-library>
    fn add_to_library(&self, kind: LibraryAdd, id: &str) -> Result<()>;
    /// `GET /v1/me/library/artists`, following `next`. `include=catalog` fills artwork
    /// when the library artist has none.
    /// <https://developer.apple.com/documentation/applemusicapi/get-all-library-artists>
    fn library_artists(&self) -> Result<Vec<Artist>>;
    /// One library artist plus `GET /v1/me/library/artists/{id}/albums`.
    /// Songs are that response's album tracks when Apple includes them.
    /// <https://developer.apple.com/documentation/applemusicapi/get-a-library-artist-s-relationship-directly-by-name>
    fn library_artist(&self, id: &str) -> Result<Artist>;
    /// Whether [`Catalog::library_artist`] already hydrates the account favourite mark on
    /// the detail response. When true, callers must not retry the catalog request in the UI.
    fn hydrates_library_artist_favorites(&self) -> bool {
        false
    }
    /// Personal mixes from the "Made for You" recommendations group, plus Replay
    /// library playlists. Apple documents no separate Replay endpoint.
    /// <https://developer.apple.com/documentation/applemusicapi/get-a-recommendation>
    fn made_for_you(&self) -> Result<Vec<Playlist>>;
    /// Filters a loaded library before sending its personal mixes to the background worker.
    fn is_personal_mix(&self, _playlist: &Playlist) -> bool {
        true
    }
    /// [`Catalog::made_for_you`] using library playlists the caller already loaded.
    /// Catalogs without a reuse path ignore the hint and answer via [`Catalog::made_for_you`].
    fn made_for_you_with_library(&self, _library_playlists: &[Playlist]) -> Result<Vec<Playlist>> {
        self.made_for_you()
    }
    /// The albums, playlists and stations the user plays most:
    /// `GET /v1/me/history/heavy-rotation`. Shown with Made for You, not on Home.
    /// <https://developer.apple.com/documentation/applemusicapi/get-heavy-rotation-content>
    fn heavy_rotation(&self) -> Result<Vec<Item>> {
        Ok(Vec::new())
    }
    /// Raw image bytes for artwork (JPEG/PNG), any size.
    fn image(&self, url: &str) -> Result<Vec<u8>>;
    /// `GET /v1/catalog/{sf}/songs/{id}` for richer song metadata (`composerName`, `isrc`, …).
    fn song(&self, _id: &str) -> Result<Track> {
        Err(Error::NotFound)
    }
    /// The songs with these catalog or library ids. Leaves out the ones Apple does not have.
    fn songs(&self, ids: &[&str]) -> Result<Vec<Track>> {
        ids.iter()
            .map(|id| self.song(id))
            .filter(|song| !matches!(song, Err(Error::NotFound)))
            .collect()
    }

    /// Live radio (`filter[featured]=apple-music-live-radio`), the personal station
    /// (`filter[identity]=personal`), recently played stations, and station genres.
    fn radio(&self) -> Result<RadioHome> {
        Err(Error::Other("radio is not available".into()))
    }
    /// `GET /v1/catalog/{storefront}/stations/{id}`.
    fn station(&self, _id: &str) -> Result<Station> {
        Err(Error::NotFound)
    }
    /// `GET /v1/catalog/{storefront}/songs/{id}/station`.
    fn station_for_song(&self, _id: &str) -> Result<Station> {
        Err(Error::NotFound)
    }
    /// `GET /v1/catalog/{storefront}/artists/{id}/station`.
    fn station_for_artist(&self, _id: &str) -> Result<Station> {
        Err(Error::NotFound)
    }
    /// Actual ratings for catalog and library song IDs.
    ///
    /// Implementations return one entry per requested ID they could classify. A response error
    /// leaves state unknown; an explicit `NotFavorite` means the valid ratings answer had no
    /// positive rating for that ID.
    fn song_favorites(&self, _ids: &[String]) -> Result<Vec<(String, FavoriteState)>> {
        Ok(Vec::new())
    }

    /// Whether this catalog can hydrate song favorite state from the account.
    fn supports_song_favorites(&self) -> bool {
        false
    }

    /// Marks a catalog or library song as a favourite, or removes its rating.
    ///
    /// `id` may be a catalog ID or an `i.*` library-song ID.
    fn set_song_favorite(&self, _id: &str, _favorite: bool) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot update song favorites".into(),
        ))
    }

    /// Stores Apple's dislike rating for “Suggest Less like this”.
    fn suggest_less(&self, _id: &str) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot suggest fewer songs".into(),
        ))
    }

    /// Marks a catalog artist as a favourite, or removes it from the account's favourites.
    fn set_artist_favorite(&self, _id: &str, _favorite: bool) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot update artist favorites".into(),
        ))
    }

    /// Create the continuous AutoPlay feed for the tail of the playback queue.
    fn autoplay_station(
        &self,
        _ids: &[String],
        _container: Option<&AutoplayContainer>,
    ) -> Result<String> {
        Err(Error::NotFound)
    }
    /// Top up the continuous queue without replacing the remaining picks.
    fn autoplay_tracks(&self, id: &str, offset: usize, limit: usize) -> Result<StationTracks> {
        let mut page = self.station_tracks(id, offset)?;
        if page.tracks.len() > limit {
            page.tracks.truncate(limit);
            page.has_more = true;
        }
        Ok(page)
    }
    /// The next songs for a track-format station.
    ///
    /// Apple's web player uses `POST /v1/me/stations/next-tracks/{id}` (no offset;
    /// each call is the next page). `offset` is only the mock's page index, so a
    /// refill can still walk a finite list. `has_more` means this page contained
    /// songs. A client that cannot fetch the page returns an error.
    fn station_tracks(&self, _id: &str, _offset: usize) -> Result<StationTracks> {
        Err(Error::Other("station tracks are not available".into()))
    }
    /// `POST /v1/me/library/playlists`. `description` is omitted when empty.
    /// Tracks are optional (`relationships.tracks`). The returned playlist's id
    /// is the one Apple assigned.
    ///
    /// <https://developer.apple.com/documentation/applemusicapi/create-a-new-library-playlist>
    fn create_library_playlist(
        &self,
        name: &str,
        description: Option<&str>,
        tracks: &[Track],
    ) -> Result<Playlist> {
        let _ = (name, description, tracks);
        Err(Error::Other(
            "this catalog cannot create library playlists".into(),
        ))
    }
    /// Creates a library playlist while preserving partial/uncertain server success.
    /// Catalogs that create atomically only need to implement [`Self::create_library_playlist`].
    fn create_library_playlist_outcome(
        &self,
        name: &str,
        description: Option<&str>,
        tracks: &[Track],
    ) -> Result<CreatePlaylistOutcome> {
        self.create_library_playlist(name, description, tracks)
            .map(CreatePlaylistOutcome::Complete)
    }
    /// `POST /v1/me/library/playlists/{id}/tracks`. Append-only: Apple adds the
    /// tracks at the end and does not reorder.
    ///
    /// <https://developer.apple.com/documentation/applemusicapi/add-tracks-to-a-library-playlist>
    fn add_playlist_tracks(&self, id: &str, tracks: &[Track]) -> Result<()> {
        let _ = (id, tracks);
        Err(Error::Other(
            "this catalog cannot add tracks to a library playlist".into(),
        ))
    }
    /// Links a newly created library playlist to its catalog counterpart so official Apple
    /// clients show its pins: `POST /v1/me/library/playlists/{id}/catalog`.
    fn link_library_playlist_catalog(&self, _id: &str) -> Result<()> {
        Ok(())
    }

    /// Fresh complete playlist plus the exact server occurrence identities in order.
    ///
    /// Catalogs that can enforce strict completeness override this; the fallback is suitable
    /// for simple in-memory collections.
    fn playlist_for_update(&self, id: &str) -> Result<(Playlist, Vec<PlaylistTrackRef>)> {
        let playlist = self.playlist(id)?;
        let refs = PlaylistTrackRef::from_tracks(&playlist.tracks).ok_or(Error::Incomplete)?;
        Ok((playlist, refs))
    }

    /// Reorders or removes existing occurrences with a fresh snapshot comparison before PUT.
    ///
    /// Apple's library API documents no conditional write for this full-list replacement, so
    /// the GET/compare/PUT sequence cannot be made atomic by the server. Implementations must
    /// prepare the request before `guard`, then call `guard` immediately before sending the
    /// single PUT and never replay that PUT. `guard` lets callers cancel when the account epoch
    /// changed after the fresh GET; returning an error must prevent the PUT.
    fn edit_library_playlist_tracks_guarded(
        &self,
        id: &str,
        expected: &[PlaylistTrackRef],
        desired: &[PlaylistTrackRef],
        guard: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let preserves = playlist_rewrite_preserves_contents(expected, desired);
        let (playlist, current) = self.playlist_for_update(id)?;
        if !playlist.is_library || !playlist.can_edit || playlist.is_favorite_songs() {
            return Err(Error::ReadOnly);
        }
        if current != expected || !preserves {
            return Err(Error::Conflict);
        }
        guard()?;
        self.replace_library_playlist_tracks(id, desired)
    }

    /// Unconditional wrapper for callers without an account epoch guard.
    fn edit_library_playlist_tracks(
        &self,
        id: &str,
        expected: &[PlaylistTrackRef],
        desired: &[PlaylistTrackRef],
    ) -> Result<()> {
        self.edit_library_playlist_tracks_guarded(id, expected, desired, &|| Ok::<(), Error>(()))
    }

    /// Full ordered replacement of a library playlist's tracks.
    /// Callers normally use [`Catalog::edit_library_playlist_tracks_guarded`], which checks
    /// freshness and the caller's session immediately before the destructive replacement.
    fn replace_library_playlist_tracks(
        &self,
        _id: &str,
        _tracks: &[PlaylistTrackRef],
    ) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot rewrite playlist tracks".into(),
        ))
    }

    /// Deletes one of the signed-in account's editable library playlists.
    fn delete_library_playlist(&self, _id: &str) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot delete library playlists".into(),
        ))
    }

    /// Whether this catalog can read the signed-in account's profile details.
    fn supports_account_profile(&self) -> bool {
        false
    }

    /// Account photo, display name, handle and subscription state from Apple.
    fn account_profile(&self) -> Result<AccountProfile> {
        Err(Error::Other(
            "this catalog cannot read the account profile".into(),
        ))
    }

    /// Whether this catalog can read the account's nested library playlist folders.
    fn supports_playlist_folders(&self) -> bool {
        false
    }

    /// Every readable playlist folder, parent before child, nested at all depths.
    fn library_playlist_folders(&self) -> Result<Vec<PlaylistFolder>> {
        Ok(Vec::new())
    }

    /// Whether this catalog can read and change the account's library pins.
    fn supports_library_pins(&self) -> bool {
        false
    }

    /// Every account pin, in Apple's pin order, across all pages.
    fn library_pins(&self) -> Result<Vec<LibraryPin>> {
        Ok(Vec::new())
    }

    /// Pins or unpins an account library playlist on Apple's servers.
    fn set_playlist_pinned(&self, _id: &str, _pinned: bool) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot update library playlist pins".into(),
        ))
    }

    /// Moves a pinned playlist after `"top"` or another pin's `positionUUID`.
    fn move_playlist_pin(&self, _id: &str, _after: &str) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot reorder library playlist pins".into(),
        ))
    }

    /// Pins or unpins a library song by its resolved `i.*` library ID.
    fn set_song_pinned(&self, _id: &str, _pinned: bool) -> Result<()> {
        Err(Error::Other(
            "this catalog cannot update library song pins".into(),
        ))
    }
}

// ── Audio output & equalizer ─────────────────────────────────────────────────

/// Short labels for the 10 ISO octave equalizer bands (31.25 Hz – 16 kHz).
pub const EQ_BAND_LABELS: [&str; 10] = [
    "32", "64", "125", "250", "500", "1K", "2K", "4K", "8K", "16K",
];

/// Centre frequencies of the equalizer bands, in Hz.
pub const EQ_BANDS_HZ: [f64; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
/// Lowest preamp offered by the manual controls. Stacked parametric boosts can need more
/// attenuation than the 10-band curve's all-bands-at-+12 dB curve, which needs about 24 dB.
pub const EQ_PREAMP_MIN_DB: f32 = -48.0;
/// Highest preamp, in dB.
pub const EQ_PREAMP_MAX_DB: f32 = 12.0;
/// Hard lower bound for stored, imported, and automatically inherited preamp values. Automatic
/// attenuation for 24 stacked boosts can exceed the manual slider range, and those values keep
/// their headroom through profile round trips, preferences, manual takeover, and playback.
pub const EQ_PREAMP_FLOOR_DB: f32 = -1200.0;

/// Clamps a preamp value to the storable and playable range; non-finite values become 0 dB.
pub fn clamp_eq_preamp_db(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(EQ_PREAMP_FLOOR_DB, EQ_PREAMP_MAX_DB)
    } else {
        0.0
    }
}

/// Q of every equalizer band: one octave wide at the -3 dB points of the boost.
pub const EQ_BAND_Q: f64 = std::f64::consts::SQRT_2;

/// What an [`AudioOutputDevice`] plays through, for its icon.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OutputKind {
    #[default]
    Speaker,
    Headphones,
    /// HDMI or DisplayPort: a monitor or TV.
    Display,
    Usb,
    Bluetooth,
}

/// An audio output device reported by [`Playback`] (PipeWire/PulseAudio sink, etc.).
/// Backends list only devices that can play: an HDMI port without a display is left out.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioOutputDevice {
    /// Pass to [`Playback::set_output_device`]; `""` there follows the system default.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub detail: String,
    /// Where audio goes now: the chosen device, or the system default when none is chosen
    /// or the chosen one is unplugged.
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub kind: OutputKind,
    /// The system's current default output. Choosing it follows the system default.
    #[serde(default)]
    pub system_default: bool,
}

/// Apple Music's 10-band equalizer presets, plus `Custom` when bands are adjusted manually.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum EqualizerPreset {
    #[default]
    Flat,
    Acoustic,
    BassBooster,
    Classical,
    Dance,
    Electronic,
    HipHop,
    Jazz,
    Pop,
    RAndB,
    Rock,
    SpokenWord,
    VocalBooster,
    Custom,
}

impl EqualizerPreset {
    /// All built-in named presets, in Apple Music's order.
    pub const ALL: [EqualizerPreset; 13] = [
        EqualizerPreset::Flat,
        EqualizerPreset::Acoustic,
        EqualizerPreset::BassBooster,
        EqualizerPreset::Classical,
        EqualizerPreset::Dance,
        EqualizerPreset::Electronic,
        EqualizerPreset::HipHop,
        EqualizerPreset::Jazz,
        EqualizerPreset::Pop,
        EqualizerPreset::RAndB,
        EqualizerPreset::Rock,
        EqualizerPreset::SpokenWord,
        EqualizerPreset::VocalBooster,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EqualizerPreset::Flat => "Flat",
            EqualizerPreset::Acoustic => "Acoustic",
            EqualizerPreset::BassBooster => "Bass Booster",
            EqualizerPreset::Classical => "Classical",
            EqualizerPreset::Dance => "Dance",
            EqualizerPreset::Electronic => "Electronic",
            EqualizerPreset::HipHop => "Hip-Hop",
            EqualizerPreset::Jazz => "Jazz",
            EqualizerPreset::Pop => "Pop",
            EqualizerPreset::RAndB => "R&B",
            EqualizerPreset::Rock => "Rock",
            EqualizerPreset::SpokenWord => "Spoken Word",
            EqualizerPreset::VocalBooster => "Vocal Booster",
            EqualizerPreset::Custom => "Custom",
        }
    }

    /// 10-band gains in dB (`[-12.0, +12.0]`) aligned to ISO octaves 32 Hz – 16 kHz.
    pub fn bands(self) -> [f32; 10] {
        match self {
            EqualizerPreset::Flat | EqualizerPreset::Custom => [0.0; 10],
            EqualizerPreset::Acoustic => [5.0, 5.0, 4.0, 1.0, 2.0, 2.0, 3.0, 4.0, 3.0, 2.0],
            EqualizerPreset::BassBooster => [5.0, 4.0, 3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            EqualizerPreset::Classical => [5.0, 4.0, 3.0, 2.5, -1.5, -1.5, 0.0, 2.0, 3.0, 4.0],
            EqualizerPreset::Dance => [4.0, 7.0, 5.0, 0.0, 2.0, 3.5, 5.0, 4.5, 3.5, 0.0],
            EqualizerPreset::Electronic => [4.5, 4.0, 1.5, 0.0, -2.0, 2.0, 1.0, 1.5, 4.0, 5.0],
            EqualizerPreset::HipHop => [5.0, 4.5, 1.5, 3.0, -1.0, -1.0, 1.5, -0.5, 2.0, 3.0],
            EqualizerPreset::Jazz => [4.0, 3.0, 1.5, 2.0, -1.5, -1.5, 0.0, 1.5, 3.0, 4.0],
            EqualizerPreset::Pop => [-1.5, -1.0, 0.0, 2.0, 4.0, 4.0, 2.0, 0.0, -1.5, -2.0],
            EqualizerPreset::RAndB => [3.0, 7.0, 6.0, 1.5, -2.0, -1.5, 2.0, 3.0, 3.5, 4.0],
            EqualizerPreset::Rock => [5.0, 4.0, 3.0, 1.5, -0.5, -1.0, 0.5, 2.5, 3.5, 4.5],
            EqualizerPreset::SpokenWord => [-3.0, -0.5, 0.0, 1.0, 3.5, 4.5, 5.0, 4.5, 2.5, 0.0],
            EqualizerPreset::VocalBooster => [-1.5, -3.0, -3.0, 1.5, 3.5, 3.5, 3.0, 1.5, 0.0, -1.5],
        }
    }
}

/// Persisted and live 10-band equalizer state.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(from = "SavedEqualizer")]
pub struct EqualizerSettings {
    pub enabled: bool,
    pub preset: EqualizerPreset,
    /// Lower the level to make room for the boosts, in place of `preamp`.
    pub auto_preamp: bool,
    /// Preamp in dB (`[-48.0, +12.0]` manually; takeover may inherit stronger attenuation) while
    /// `auto_preamp` is off.
    pub preamp: f32,
    /// 10 band gains in dB (`[-12.0, +12.0]`).
    pub bands: [f32; 10],
    /// Active equalizer editor: the classic 10-band curve or the parametric filters.
    pub mode: EqualizerMode,
    /// Up to 24 parametric filters, saved alongside the 10-band curve.
    pub parametric: ParamEq,
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: EqualizerPreset::Flat,
            auto_preamp: true,
            preamp: 0.0,
            bands: [0.0; 10],
            mode: EqualizerMode::Graphic,
            parametric: ParamEq::default(),
        }
    }
}

/// [`EqualizerSettings`] as saved.
#[derive(Default, Deserialize)]
#[serde(default)]
struct SavedEqualizer {
    enabled: bool,
    preset: EqualizerPreset,
    /// Missing before Lyra had an automatic preamp.
    auto_preamp: Option<bool>,
    preamp: f32,
    bands: [f32; 10],
    mode: EqualizerMode,
    parametric: ParamEq,
}

impl From<SavedEqualizer> for EqualizerSettings {
    fn from(saved: SavedEqualizer) -> Self {
        Self {
            enabled: saved.enabled,
            preset: saved.preset,
            // A preamp that someone set by hand stays as it is.
            auto_preamp: saved.auto_preamp.unwrap_or(saved.preamp == 0.0),
            preamp: clamp_eq_preamp_db(saved.preamp),
            bands: saved.bands,
            mode: saved.mode,
            parametric: saved.parametric,
        }
    }
}

impl EqualizerSettings {
    /// The preamp that applies when no stream sample rate is active, in dB.
    pub fn preamp_db(&self) -> f32 {
        if self.auto_preamp {
            match self.mode {
                EqualizerMode::Graphic => auto_preamp_db(&self.bands),
                EqualizerMode::Parametric => parametric_auto_preamp_db(&self.parametric),
            }
        } else {
            self.preamp
        }
    }

    /// The preamp that applies to a stream at `rate` Hz, in dB.
    pub fn preamp_db_for_rate(&self, rate: u32) -> f32 {
        if self.auto_preamp {
            match self.mode {
                EqualizerMode::Graphic => auto_preamp_db_for_rate(&self.bands, rate),
                EqualizerMode::Parametric => {
                    parametric_auto_preamp_db_for_rate(&self.parametric, rate)
                }
            }
        } else {
            self.preamp
        }
    }

    /// Take over the automatic level unchanged when switching to manual gain.
    pub fn set_auto_preamp(&mut self, auto: bool) {
        self.set_auto_preamp_for_rate(auto, None);
    }

    /// Take over the automatic level active at `rate` (or the rate-independent fallback when
    /// `None`) when switching to manual gain.
    pub fn set_auto_preamp_for_rate(&mut self, auto: bool, rate: Option<u32>) {
        if self.auto_preamp && !auto {
            let current = match rate {
                Some(rate) => self.preamp_db_for_rate(rate),
                None => self.preamp_db(),
            };
            self.preamp = clamp_eq_preamp_db(current);
        }
        self.auto_preamp = auto;
    }

    pub fn apply_preset(&mut self, preset: EqualizerPreset) {
        self.preset = preset;
        if preset != EqualizerPreset::Custom {
            self.bands = preset.bands();
        }
    }
}

/// Sanitizes an equalizer gain in dB the same way `lyra-audio`'s `EqFilter` does.
fn sanitize_eq_gain(gain: f32) -> f64 {
    if gain.is_finite() {
        f64::from(gain.clamp(-24.0, 24.0))
    } else {
        0.0
    }
}

/// Converts a positive curve peak in dB into a non-positive preamp rounded up to the 0.1 dB slider
/// resolution so steady-state boosts stay at or below 0 dB.
pub(crate) fn preamp_for_peak_db(peak: f64) -> f32 {
    if peak <= 0.0 {
        return 0.0;
    }
    let tenths = (peak * 10.0 - 1e-9).ceil().max(0.0);
    if tenths == 0.0 {
        return 0.0;
    }
    let db = -(tenths / 10.0);
    if !db.is_finite() {
        return EQ_PREAMP_FLOOR_DB;
    }
    db.clamp(f64::from(EQ_PREAMP_FLOOR_DB), 0.0) as f32
}

/// The preamp, in dB, that brings the highest point of the curve of `bands` at `rate` Hz down to
/// 0 dB, so boosts stay within full scale without clipping.
///
/// Matches `lyra-audio`'s trapezoidal SVF peaking bands: any band at or above Nyquist
/// (`centre * 2 >= rate`) is inactive and contributes 0 dB. Allocates no heap memory so it can be
/// called directly on the audio thread.
pub fn auto_preamp_db_for_rate(bands: &[f32; 10], rate: u32) -> f32 {
    preamp_for_peak_db(eq_peak_db_for_rate(bands, rate))
}

/// Worst-case automatic preamp across the standard streaming sample rates, used when no stream
/// rate is active yet.
fn auto_preamp_db(bands: &[f32; 10]) -> f32 {
    const RATES: [u32; 4] = [44_100, 48_000, 96_000, 192_000];
    let peak = RATES
        .into_iter()
        .map(|rate| eq_peak_db_for_rate(bands, rate))
        .fold(0.0, f64::max);
    preamp_for_peak_db(peak)
}

/// Maximum steady-state gain in dB of the 10-band SVF cascade across `(0, rate / 2)`, or `0.0`
/// when the curve never rises above unity.
fn eq_peak_db_for_rate(bands: &[f32; 10], rate: u32) -> f64 {
    if rate == 0 {
        return 0.0;
    }
    let rate = f64::from(rate);
    // `(g, 1/g, (amp/Q)^2, (1/(amp*Q))^2)` for each non-zero band below Nyquist.
    let mut active = [(0.0f64, 0.0f64, 0.0f64, 0.0f64); 10];
    let mut len = 0usize;
    let mut any_boost = false;
    for (&centre, &raw_gain) in EQ_BANDS_HZ.iter().zip(bands) {
        if centre * 2.0 >= rate {
            continue;
        }
        let gain = sanitize_eq_gain(raw_gain);
        let g = (std::f64::consts::PI * centre / rate).tan();
        if gain == 0.0 || !g.is_finite() || g <= 0.0 {
            continue;
        }
        any_boost |= gain > 0.0;
        let amp = 10f64.powf(gain / 40.0);
        active[len] = (
            g,
            1.0 / g,
            (amp / EQ_BAND_Q).powi(2),
            (1.0 / (amp * EQ_BAND_Q)).powi(2),
        );
        len += 1;
    }
    if !any_boost || len == 0 {
        return 0.0;
    }
    let active = &active[..len];
    let power_at = |u: f64| -> f64 {
        active.iter().fold(1.0, |power, &(_, inv_g, num_c, den_c)| {
            let w2 = (u * inv_g).powi(2);
            let off = (1.0 - w2).powi(2);
            power * (off + w2 * num_c) / (off + w2 * den_c)
        })
    };

    const INV_PHI: f64 = 0.618_033_988_749_894_9;
    let refine = |lo: f64, hi: f64| -> f64 {
        let (mut a, mut b) = (lo.ln(), hi.ln());
        let (mut c, mut d) = (b - (b - a) * INV_PHI, a + (b - a) * INV_PHI);
        let (mut fc, mut fd) = (power_at(c.exp()), power_at(d.exp()));
        for _ in 0..12 {
            if fc >= fd {
                (b, d, fd) = (d, c, fc);
                c = b - (b - a) * INV_PHI;
                fc = power_at(c.exp());
            } else {
                (a, c, fc) = (c, d, fd);
                d = a + (b - a) * INV_PHI;
                fd = power_at(d.exp());
            }
        }
        fc.max(fd)
    };

    // Sweep logarithmically in warped frequency across [g_min / 8, g_max * 8], refining every
    // local maximum and around each active band centre (including warped near-Nyquist bands).
    const STEPS: usize = 256;
    let (u_lo, u_hi) = (active[0].0 / 8.0, active[len - 1].0 * 8.0);
    let ratio = (u_hi / u_lo).powf(1.0 / STEPS as f64);
    let (mut prev_u, mut cur_u) = (u_lo, u_lo * ratio);
    let (mut prev_p, mut cur_p) = (power_at(prev_u), power_at(cur_u));
    let mut max_power = 1.0f64.max(prev_p).max(cur_p);
    for step in 2..=STEPS {
        let next_u = if step == STEPS { u_hi } else { cur_u * ratio };
        let next_p = power_at(next_u);
        max_power = max_power.max(next_p);
        if cur_p >= prev_p && cur_p >= next_p && cur_p > 1.0 {
            max_power = max_power.max(refine(prev_u, next_u));
        }
        (prev_u, prev_p, cur_u, cur_p) = (cur_u, cur_p, next_u, next_p);
    }
    for &(g, ..) in active {
        max_power = max_power.max(power_at(g)).max(refine(g * 0.85, g * 1.18));
    }
    if max_power <= 1.0 {
        0.0
    } else {
        10.0 * max_power.log10()
    }
}

/// Lossless-capable playback. Implemented by `lyra_player::NativePlayback`.
pub trait Playback: Send + Sync {
    /// Tells the backend that any earlier play or stop request before `seq` is obsolete.
    /// Called on the UI thread before spawning the next worker, so it must not block.
    fn supersede_before(&self, _seq: u64) {}
    /// Opens a session for `track` and starts playing at `start_ms`.
    fn play(&self, track: &Track, pref: PlaybackPref, start_ms: u64) -> Result<StreamQuality>;
    /// [`Self::play`] for a song the user starts. Bit-perfect sound is at full level, so only this
    /// may play it on a new system default, or again after its output was lost or refused.
    fn play_chosen(
        &self,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
    ) -> Result<StreamQuality> {
        self.play(track, pref, start_ms)
    }
    /// [`Self::play`] or [`Self::play_chosen`] carrying the caller's monotonic request sequence
    /// (starting at 1). A request older than one already seen or applied is ignored.
    fn play_for(
        &self,
        _seq: u64,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
        chosen: bool,
    ) -> Result<StreamQuality> {
        if chosen {
            self.play_chosen(track, pref, start_ms)
        } else {
            self.play(track, pref, start_ms)
        }
    }
    /// Tells the backend whether the song is to be paused, also one that has yet to open. No sound
    /// starts during a pause from then on. The answer is for the [`Self::pause_for`] or
    /// [`Self::resume_for`] that carries it out, which does nothing once it is late.
    /// Called on the UI thread before spawning the worker, so it must not block.
    fn want_paused(&self, _paused: bool) -> u64 {
        0
    }
    fn pause_for(&self, _wanted: u64) -> Result<()> {
        self.pause()
    }
    /// `chosen` is for Play. If bit-perfect sound lost its output, only this goes on, on what
    /// is the output now.
    fn resume_for(&self, _wanted: u64, _chosen: bool) -> Result<()> {
        self.resume()
    }
    fn pause(&self) -> Result<()>;
    fn resume(&self) -> Result<()>;
    fn stop(&self) -> Result<()>;
    /// [`Self::stop`] carrying the caller's monotonic request sequence (starting at 1).
    /// A stop older than a play or stop already seen or applied is ignored.
    fn stop_for(&self, _seq: u64) -> Result<()> {
        self.stop()
    }
    fn seek(&self, position_ms: u64) -> Result<()>;
    /// 0–100.
    fn set_volume(&self, volume: u8) -> Result<()>;
    fn status(&self) -> Result<PlayerStatus>;
    /// Tell the playback backend what comes next so it can pre-warm (decrypt ahead) for gapless starts.
    fn prefetch(&self, upcoming: &[Track], pref: PlaybackPref) -> Result<()>;
    fn lossless_status(&self) -> Result<LosslessStatus>;
    fn drm_sign_in(&self, apple_id: &str, password: &str) -> Result<DrmAuthStep>;
    fn drm_submit_code(&self, code: &str) -> Result<DrmAuthStep>;
    /// Ask Apple for another verification code using the password the playback backend still holds.
    /// Never sends the password again, and the backend must not log or return it.
    fn drm_resend_code(&self) -> Result<DrmAuthStep> {
        Err(Error::Other(
            "this playback backend cannot request a new verification code".into(),
        ))
    }
    /// Abort a sign-in waiting for a verification code. Does not sign an existing session out.
    fn drm_cancel_sign_in(&self) -> Result<()> {
        Ok(())
    }
    fn drm_sign_out(&self) -> Result<()>;
    /// The signed-in DRM account's Media-User-Token and storefront, so the library can use the
    /// same sign-in. `Error::Unauthorized` when no DRM account is signed in.
    fn drm_account(&self) -> Result<DrmAccount> {
        Err(Error::Other(
            "this playback backend has no DRM account".into(),
        ))
    }
    /// Hand the web credentials to the playback backend (it needs both tokens to open sessions).
    fn set_credentials(&self, creds: &Credentials) -> Result<()>;
    /// Available audio output devices (PipeWire/PulseAudio sinks, etc.).
    fn output_devices(&self) -> Result<Vec<AudioOutputDevice>> {
        Ok(Vec::new())
    }
    /// Switches live audio output to `device_id` (empty string = system default).
    fn set_output_device(&self, _device_id: &str) -> Result<()> {
        Err(Error::Other("audio output selection unavailable".into()))
    }
    /// Applies or disables the live 10-band equalizer.
    fn set_equalizer(&self, _eq: &EqualizerSettings) -> Result<()> {
        Err(Error::Other("equalizer unavailable".into()))
    }
    /// Configures how playback transitions between consecutive tracks.
    fn set_transition_mode(&self, _mode: TransitionMode) -> Result<()> {
        Ok(())
    }
    /// Enables, disables, or adjusts Sound Check / EBU R128 loudness normalisation.
    fn set_loudness_norm(&self, _settings: LoudnessSettings) -> Result<()> {
        Ok(())
    }
    /// Enables, disables, or adjusts real-time Sing-Along vocal reduction.
    fn set_sing_along(&self, _settings: SingAlongSettings) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_track_refs_distinguish_library_and_catalog_occurrences() {
        let library = Track {
            id: "1440".into(),
            cloud_id: Some("i.abc".into()),
            ..Track::default()
        };
        let catalog = Track {
            id: "1440".into(),
            ..Track::default()
        };
        let video = Track {
            id: "i.vid".into(),
            is_music_video: true,
            ..Track::default()
        };
        assert_eq!(
            PlaylistTrackRef::from_track(&library),
            Some(PlaylistTrackRef {
                id: "i.abc".into(),
                kind: PlaylistTrackKind::LibrarySong,
            })
        );
        assert_eq!(
            PlaylistTrackRef::from_track(&catalog),
            Some(PlaylistTrackRef {
                id: "1440".into(),
                kind: PlaylistTrackKind::Song,
            })
        );
        assert_eq!(
            PlaylistTrackRef::from_track(&video),
            Some(PlaylistTrackRef {
                id: "i.vid".into(),
                kind: PlaylistTrackKind::LibraryMusicVideo,
            })
        );
        assert_eq!(
            PlaylistTrackRef::from_track(&Track::default()),
            None,
            "blank identity cannot be rewritten safely"
        );
    }

    #[test]
    fn playlist_rewrite_accepts_only_reordering_and_removing_duplicates() {
        let a = PlaylistTrackRef {
            id: "a".into(),
            kind: PlaylistTrackKind::Song,
        };
        let b = PlaylistTrackRef {
            id: "b".into(),
            kind: PlaylistTrackKind::Song,
        };
        let expected = vec![a.clone(), b.clone(), a.clone()];
        assert!(playlist_rewrite_preserves_contents(
            &expected,
            &[a.clone(), a.clone(), b.clone()]
        ));
        assert!(playlist_rewrite_preserves_contents(
            &expected,
            &[a.clone(), b.clone()]
        ));
        assert!(playlist_rewrite_preserves_contents(
            &expected,
            &[a.clone(), b.clone(), a.clone()]
        ));
        assert!(!playlist_rewrite_preserves_contents(
            &expected,
            &[a.clone(), b.clone(), a.clone(), a.clone()]
        ));
        assert!(
            playlist_rewrite_preserves_contents(&expected, &[a.clone(), a.clone()]),
            "removing one existing occurrence is allowed"
        );
        let mut library_a = a.clone();
        library_a.kind = PlaylistTrackKind::LibrarySong;
        library_a.id = "i.a".into();
        assert!(!playlist_rewrite_preserves_contents(
            &expected,
            &[library_a, b, a]
        ));
    }

    #[test]
    fn automatic_preamp_makes_room_for_the_whole_curve() {
        let mut eq = EqualizerSettings {
            preamp: 3.0,
            ..EqualizerSettings::default()
        };
        assert_eq!(eq.preamp_db(), 0.0);
        // Neighbouring boosts add up to 8.7 dB with a highest slider of 7 dB.
        eq.apply_preset(EqualizerPreset::Dance);
        assert!(
            (-8.9..=-8.6).contains(&eq.preamp_db()),
            "{}",
            eq.preamp_db()
        );
        // Cuts alone never raise the level.
        eq.bands = [-12.0; 10];
        assert_eq!(eq.preamp_db(), 0.0);
        eq.auto_preamp = false;
        assert_eq!(eq.preamp_db(), 3.0);
    }

    #[test]
    fn manual_gain_preserves_the_maximum_custom_curve_preamp() {
        let mut eq = EqualizerSettings {
            bands: [12.0; 10],
            ..EqualizerSettings::default()
        };
        let automatic = eq.preamp_db();
        assert!((EQ_PREAMP_MIN_DB..-12.0).contains(&automatic));
        eq.set_auto_preamp(false);
        assert_eq!(eq.preamp_db(), automatic);
        let restored: EqualizerSettings =
            serde_json::from_str(&serde_json::to_string(&eq).unwrap()).unwrap();
        assert_eq!(restored.preamp_db(), automatic);
    }

    #[test]
    fn stacked_parametric_boosts_keep_headroom_below_manual_minimum() {
        assert_eq!(EQ_PREAMP_MIN_DB, -48.0);
        let mut eq = EqualizerSettings {
            mode: EqualizerMode::Parametric,
            ..EqualizerSettings::default()
        };
        for _ in 0..3 {
            assert!(eq.parametric.push(ParamFilter {
                kind: ParamFilterKind::Peak,
                frequency: 1_000.0,
                gain: 24.0,
                q: 1.0,
                ..ParamFilter::default()
            }));
        }
        let automatic = eq.preamp_db();
        assert!(
            automatic < EQ_PREAMP_MIN_DB,
            "stacked boosts need stronger attenuation than the manual minimum: {automatic}"
        );
        let exported = EqProfile {
            preamp_db: automatic,
            filters: eq.parametric,
            skipped: 0,
        }
        .write();
        let imported = EqProfile::parse(&exported).expect("round trip");
        assert!(
            (imported.preamp_db - automatic).abs() < 0.051,
            "APO round trip lost headroom: {automatic} -> {}",
            imported.preamp_db
        );

        eq.set_auto_preamp(false);
        assert_eq!(eq.preamp, automatic);
        assert_eq!(eq.preamp_db(), automatic);
        let saved: EqualizerSettings =
            serde_json::from_str(&serde_json::to_string(&eq).unwrap()).unwrap();
        assert_eq!(saved.preamp, automatic);
        assert_eq!(saved.preamp_db(), automatic);

        let mut manual = EqualizerSettings {
            auto_preamp: false,
            preamp: -48.0,
            ..EqualizerSettings::default()
        };
        assert_eq!(manual.preamp_db(), -48.0);
        manual.preamp = -1e9;
        assert_eq!(clamp_eq_preamp_db(manual.preamp), EQ_PREAMP_FLOOR_DB);
    }

    #[test]
    fn automatic_preamp_for_rate_respects_nyquist_cutoff_and_admitted_rates() {
        // 8 kHz +12 dB with 16 kHz -12 dB: at 44.1 kHz the 16 kHz cut pulls down 8 kHz,
        // while at 32 kHz the 16 kHz band is at Nyquist and inactive, so 8 kHz needs full -12 dB.
        let mut eq = EqualizerSettings {
            bands: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, -12.0],
            ..EqualizerSettings::default()
        };
        assert_eq!(eq.preamp_db_for_rate(32_000), -12.0);
        // At higher rates the 16 kHz cut is active and pulls down the 8 kHz boost,
        // so 32 kHz requires strictly more attenuation than 44.1 kHz and 192 kHz.
        assert!(eq.preamp_db_for_rate(44_100) > eq.preamp_db_for_rate(32_000));
        assert!(eq.preamp_db_for_rate(192_000) > eq.preamp_db_for_rate(44_100));
        assert!(eq.preamp_db() > -12.0);
        // Switching to manual while playing a 32 kHz stream keeps the active 32 kHz gain.
        eq.set_auto_preamp_for_rate(false, Some(32_000));
        assert_eq!(eq.preamp_db_for_rate(32_000), -12.0);
        assert_eq!(eq.preamp_db(), -12.0);

        // Bands at or above Nyquist contribute no boost and require no attenuation.
        let high_only = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0];
        assert_eq!(auto_preamp_db_for_rate(&high_only, 8_000), 0.0);
        assert_eq!(auto_preamp_db_for_rate(&high_only, 32_000), 0.0);
        assert_eq!(auto_preamp_db_for_rate(&high_only, 32_001), -12.0);
        assert_eq!(auto_preamp_db_for_rate(&high_only, 384_000), -12.0);

        // Adjacent boosts near Nyquist with a tiny skirt overlap round up strictly so
        // steady-state gain never exceeds 0 dB, while an isolated boost stays exact.
        let near_nyquist_pair = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 12.0, 0.0];
        assert_eq!(auto_preamp_db_for_rate(&near_nyquist_pair, 16_001), -12.1);
        let isolated_8k = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 0.0];
        assert_eq!(auto_preamp_db_for_rate(&isolated_8k, 16_001), -12.0);

        // Non-finite gains are ignored and zero rate yields 0 dB without panicking.
        let nan_bands = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
        ];
        assert_eq!(auto_preamp_db_for_rate(&nan_bands, 48_000), 0.0);
        assert_eq!(auto_preamp_db_for_rate(&[12.0; 10], 0), 0.0);
    }

    #[test]
    fn saved_equalizers_without_automatic_preamp_keep_one_set_by_hand() {
        let load = |json: &str| serde_json::from_str::<EqualizerSettings>(json).unwrap();
        assert_eq!(load("{}"), EqualizerSettings::default());
        assert!(load(r#"{"enabled":true,"preset":"Dance","preamp":0.0}"#).auto_preamp);
        let by_hand = load(r#"{"enabled":true,"preamp":-4.5}"#);
        assert!(!by_hand.auto_preamp);
        assert_eq!(by_hand.preamp_db(), -4.5);
        // 0 dB set by hand since then stays.
        let zero = EqualizerSettings {
            auto_preamp: false,
            ..EqualizerSettings::default()
        };
        assert_eq!(load(&serde_json::to_string(&zero).unwrap()), zero);
    }

    #[test]
    fn release_labels_follow_apple_dates() {
        assert_eq!(
            format_release_date("2001-03-12").as_deref(),
            Some("March 12, 2001")
        );
        assert_eq!(
            format_release_date(" 2014-06-02T00:00:00Z ").as_deref(),
            Some("June 2, 2014")
        );
        assert_eq!(
            format_release_date("2001-03").as_deref(),
            Some("March 2001")
        );
        assert_eq!(format_release_date("2001").as_deref(), Some("2001"));
        assert_eq!(format_release_date("2001-13-01"), None);
        assert_eq!(format_release_date("nope"), None);
        let dated = Album {
            release_date: Some("2001-03-12".into()),
            release_year: Some(2001),
            ..Album::default()
        };
        assert_eq!(dated.release_label().as_deref(), Some("March 12, 2001"));
        let year_only = Album {
            release_year: Some(1999),
            ..Album::default()
        };
        assert_eq!(year_only.release_label().as_deref(), Some("1999"));
        assert!(!dated.explicit);
    }

    #[test]
    fn artwork_url_expands_all_placeholders_in_one_pass() {
        let art = Artwork {
            url_template: "https://example.test/art/{w}x{h}{c}.{f}".into(),
            ..Default::default()
        };
        assert_eq!(art.url(512), "https://example.test/art/512x512bb.jpg");

        let bare = Artwork {
            url_template: "{w}".into(),
            ..Default::default()
        };
        assert_eq!(bare.url(64), "64");

        let unknown = Artwork {
            url_template: "https://example.test/café/{x}/{w}x{h}".into(),
            ..Default::default()
        };
        assert_eq!(unknown.url(100), "https://example.test/café/{x}/100x100");

        let empty = Artwork::default();
        assert_eq!(empty.url(300), "");
    }

    #[test]
    fn stream_quality_label_formats_lossless_and_lossy() {
        let hi_res = StreamQuality {
            codec: "alac".into(),
            sample_rate: Some(192_000),
            bit_depth: Some(24),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        };
        assert_eq!(hi_res.label(), "24-bit/192 kHz ALAC");

        let cd = StreamQuality {
            codec: "alac".into(),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        };
        assert_eq!(cd.label(), "16-bit/44.1 kHz ALAC");

        let aac = StreamQuality {
            codec: "aac".into(),
            sample_rate: None,
            bit_depth: None,
            bitrate_kbps: Some(256),
            channels: None,
            spatial: false,
        };
        assert_eq!(aac.label(), "256 kbps AAC");

        let atmos = StreamQuality {
            codec: "atmos".into(),
            channels: Some(2),
            ..Default::default()
        };
        assert!(atmos.is_atmos());
        assert_eq!(atmos.label(), "Dolby Atmos");
        assert_eq!(atmos.channels_label(), Some("Atmos → Stereo"));
        let atmos_spatial = StreamQuality {
            codec: "atmos".into(),
            channels: Some(2),
            spatial: true,
            ..Default::default()
        };
        assert_eq!(atmos_spatial.label(), "Dolby Atmos Spatial");
        assert_eq!(atmos_spatial.channels_label(), Some("7.1.4 → Binaural"));
        let atmos_51 = StreamQuality {
            codec: "atmos".into(),
            channels: Some(6),
            ..Default::default()
        };
        assert_eq!(atmos_51.channels_label(), Some("5.1"));
        assert_eq!(atmos_51.label(), "Dolby Atmos 5.1");
        let atmos_71 = StreamQuality {
            codec: "ec-3".into(),
            channels: Some(8),
            ..Default::default()
        };
        assert!(atmos_71.is_atmos());
        let dolby_audio = |channels| StreamQuality {
            codec: "dolby-audio".into(),
            channels: Some(channels),
            ..Default::default()
        };
        assert!(dolby_audio(6).is_dolby() && !dolby_audio(6).is_atmos());
        assert_eq!(dolby_audio(6).label(), "Dolby Audio 5.1");
        assert_eq!(dolby_audio(6).channels_label(), Some("5.1"));
        assert_eq!(dolby_audio(2).label(), "Dolby Audio");
        assert_eq!(
            dolby_audio(2).channels_label(),
            Some("Dolby Audio → Stereo")
        );
        assert_eq!(atmos_71.label(), "Dolby Atmos 7.1");

        let binaural_aac = StreamQuality {
            codec: "aac".into(),
            bitrate_kbps: Some(256),
            channels: Some(2),
            spatial: true,
            ..Default::default()
        };
        assert!(binaural_aac.is_binaural() && !binaural_aac.is_atmos());
        assert_eq!(binaural_aac.label(), "256 kbps AAC");
        assert_eq!(binaural_aac.channels_label(), Some("Binaural"));
        let plain_aac = StreamQuality {
            codec: "aac".into(),
            bitrate_kbps: Some(256),
            channels: Some(2),
            ..Default::default()
        };
        assert!(!plain_aac.is_binaural());
        assert_eq!(plain_aac.channels_label(), Some("Stereo"));
    }

    #[test]
    fn apple_binaural_preference_is_typed_default_off_and_output_gated() {
        let bare: PlaybackPref = serde_json::from_str(r#"{"quality":"Lossless"}"#).unwrap();
        assert!(!bare.apple_binaural);
        let pref = PlaybackPref::with_spatial(QualityPref::Lossless, true, SpatialMode::On)
            .with_apple_binaural(true);
        assert!(pref.wants_apple_binaural() && pref.needs_output());
        let headphone = pref.for_output(true, false);
        assert!(headphone.apple_binaural && headphone.dolby_atmos);
        let surround = pref.for_output(true, true);
        assert!(!surround.apple_binaural && surround.dolby_atmos);
        let speakers = pref.for_output(false, false);
        assert!(!speakers.apple_binaural && speakers.dolby_atmos);
        let off = PlaybackPref {
            spatial: SpatialMode::Off,
            ..pref
        };
        assert!(!off.wants_apple_binaural());
        assert!(!off.for_output(true, false).apple_binaural);
        let exact = pref.with_bit_perfect(true);
        assert!(exact.bit_perfect && !exact.apple_binaural);
        assert!(!exact.wants_apple_binaural());
        let json = serde_json::to_string(&pref).unwrap();
        assert!(json.contains(r#""apple_binaural":true"#), "{json}");
        let back: PlaybackPref = serde_json::from_str(&json).unwrap();
        assert!(back.apple_binaural);
        for alias in [
            r#"{"quality":"Lossless","prefer_binaural":true}"#,
            r#"{"quality":"Lossless","binaural_atmos":true}"#,
        ] {
            let parsed: PlaybackPref = serde_json::from_str(alias).unwrap();
            assert!(parsed.apple_binaural, "{alias}");
        }
    }

    #[test]
    fn favorite_songs_goes_by_mark_then_id_then_title() {
        let playlist = |id: &str, title: &str| Playlist {
            id: id.into(),
            title: title.into(),
            is_library: true,
            ..Playlist::default()
        };
        let mut list = vec![
            playlist("p.mine", "Favorite Songs"),
            playlist("p.favorites", "Canciones favoritas"),
            playlist("p.06aW3b8", "Lieblingstitel"),
        ];
        let found = |list: &[Playlist]| Playlist::find_favorite_songs(list).map(|p| p.id.clone());
        assert_eq!(found(&list[..1]).as_deref(), Some("p.mine"));
        assert_eq!(found(&list).as_deref(), Some("p.favorites"));
        list[2].is_favorites = true;
        assert_eq!(found(&list).as_deref(), Some("p.06aW3b8"));
        assert_eq!(found(&list[1..1]), None);
    }

    #[test]
    fn transition_mode_clamps_normalizes_and_reports_windows() {
        assert_eq!(TransitionMode::default(), TransitionMode::Gapless);
        assert_eq!(
            TransitionMode::clamp_crossfade_secs(0.1),
            MIN_CROSSFADE_SECS
        );
        assert_eq!(
            TransitionMode::clamp_crossfade_secs(99.0),
            MAX_CROSSFADE_SECS
        );
        assert_eq!(
            TransitionMode::clamp_crossfade_secs(f32::NAN),
            DEFAULT_CROSSFADE_SECS
        );
        assert_eq!(
            TransitionMode::clamp_crossfade_secs(f32::INFINITY),
            DEFAULT_CROSSFADE_SECS
        );
        assert_eq!(
            TransitionMode::Crossfade {
                secs: 0.25,
                preserve_albums: false,
            }
            .normalized(),
            TransitionMode::Crossfade {
                secs: 1.0,
                preserve_albums: false,
            }
        );
        assert_eq!(TransitionMode::Gapless.effective_window_secs(), 0.0);
        assert_eq!(
            TransitionMode::crossfade(6.5, true).effective_window_secs(),
            6.5
        );
        assert_eq!(TransitionMode::AutoMix.effective_window_secs(), 50.0);
        assert_eq!(TransitionMode::Gapless.label(), "Gapless");
        assert_eq!(TransitionMode::crossfade(4.0, true).label(), "Crossfade");
        assert_eq!(TransitionMode::AutoMix.label(), "AutoMix");
    }

    #[test]
    fn favorite_state_distinguishes_unknown_from_false_and_artist_lookup_prefers_catalog_id() {
        assert_eq!(FavoriteState::default(), FavoriteState::Unknown);
        assert!(!FavoriteState::Unknown.is_known());
        assert!(!FavoriteState::Unknown.is_favorite());
        assert!(FavoriteState::NotFavorite.is_known());
        assert!(!FavoriteState::NotFavorite.is_favorite());
        assert!(FavoriteState::Favorite.is_favorite());
        assert_eq!(FavoriteState::from_option(None), FavoriteState::Unknown);
        assert_eq!(
            FavoriteState::from_option(Some(false)),
            FavoriteState::NotFavorite
        );
        assert_eq!(
            Artist {
                id: "r.library".into(),
                catalog_id: Some("123".into()),
                ..Artist::default()
            }
            .favorite_catalog_id(),
            Some("123")
        );
        assert_eq!(
            Artist {
                id: "r.library".into(),
                ..Artist::default()
            }
            .favorite_catalog_id(),
            None
        );
        let inferred = Artist {
            id: "r.library".into(),
            name: "Neon Tides".into(),
            albums: vec![Album {
                id: "a1".into(),
                artist: "Neon Tides".into(),
                artist_id: Some("42".into()),
                ..Album::default()
            }],
            ..Artist::default()
        };
        assert_eq!(inferred.favorite_catalog_id(), Some("42"));
        let mut conflicting = inferred.clone();
        conflicting.top_songs.push(Track {
            id: "s1".into(),
            title: "Song".into(),
            artist: "Neon Tides".into(),
            artist_id: Some("99".into()),
            ..Track::default()
        });
        assert_eq!(conflicting.favorite_catalog_id(), None);
        let old: Artist =
            serde_json::from_str(r#"{"id":"7","name":"A","top_songs":[],"albums":[]}"#).unwrap();
        assert_eq!(old.favorite, FavoriteState::Unknown);
    }

    #[test]
    fn loudness_and_sing_along_settings_default_and_clamp() {
        let def_loud = LoudnessSettings::default();
        assert!(!def_loud.enabled);
        assert_eq!(def_loud.target_lufs, DEFAULT_TARGET_LUFS);
        assert_eq!(LoudnessSettings::clamp_target_lufs(-40.0), MIN_TARGET_LUFS);
        assert_eq!(LoudnessSettings::clamp_target_lufs(0.0), MAX_TARGET_LUFS);
        assert_eq!(
            LoudnessSettings::clamp_target_lufs(f32::NAN),
            DEFAULT_TARGET_LUFS
        );
        assert_eq!(
            LoudnessSettings {
                enabled: true,
                target_lufs: -50.0,
            }
            .normalized(),
            LoudnessSettings {
                enabled: true,
                target_lufs: MIN_TARGET_LUFS,
            }
        );

        let def_sing = SingAlongSettings::default();
        assert!(!def_sing.enabled);
        assert_eq!(def_sing.vocal_level, DEFAULT_VOCAL_LEVEL);
        assert_eq!(SingAlongSettings::clamp_vocal_level(-1.0), 0.0);
        assert_eq!(SingAlongSettings::clamp_vocal_level(2.5), 1.0);
        assert_eq!(
            SingAlongSettings::clamp_vocal_level(f32::INFINITY),
            DEFAULT_VOCAL_LEVEL
        );
        assert_eq!(
            SingAlongSettings {
                enabled: true,
                vocal_level: 1.5,
            }
            .normalized(),
            SingAlongSettings {
                enabled: true,
                vocal_level: 1.0,
            }
        );
    }
}
