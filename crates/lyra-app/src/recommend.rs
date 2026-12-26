//! Listening history, artist affinity, and the title, artist and album keys that match
//! editions of the same song.
//!
//! Search ranks with this history. AutoPlay does not: Apple's station picks those songs.
//!
//! Persists play history and lightweight artist affinity to
//! `~/.local/state/lyra/recent-plays.json`, a [`StateFile`]. Tests and headless runs use either an
//! explicit temporary path or in-memory mode so they never touch user state.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use lyra_core::Track;
use lyra_core::files::StateFile;
use serde::{Deserialize, Serialize};

/// Maximum entries retained in the recently-heard ring buffer.
pub const MAX_RECENT_PLAYS: usize = 500;
/// Entries older than 7 days are pruned from the history.
pub const RECENT_PLAY_TTL_SECS: u64 = 7 * 24 * 3600;
/// Skips under 30 seconds (or under 25% of duration) count as rapid negative feedback.
pub const FAST_SKIP_MAX_MS: u64 = 30_000;
/// Maximum recent search queries remembered.
pub const RECENT_SEARCH_LIMIT: usize = 12;

const STORE_VERSION: u32 = 1;
const MAX_ARTIST_AFFINITY: usize = 300;

// ── Text normalization ───────────────────────────────────────────────────────

const EDITION_KEYWORDS: &[&str] = &[
    "deluxe",
    "remaster",
    "remastered",
    "remasters",
    "single",
    "bonus",
    "explicit",
    "clean",
    "edition",
    "anniversary",
    "expanded",
    "radio edit",
    "album version",
    "mono",
    "stereo",
    "feat.",
    "feat",
    "ft.",
    "ft",
    "featuring",
    "digital",
    "standard",
    "original",
    "mastered",
];

const DASH_EDITION_KEYWORDS: &[&str] = &[
    "single",
    "ep",
    "deluxe",
    "remaster",
    "remastered",
    "remasters",
    "bonus",
    "radio edit",
    "album version",
    "explicit",
    "clean",
    "edition",
    "anniversary",
    "expanded",
    "mono",
    "stereo",
];

fn contains_any_keyword(haystack: &str, keywords: &[&str]) -> bool {
    keywords
        .iter()
        .any(|kw| crate::duplicates::contains_word_or_phrase(haystack, kw))
}

fn collapse_alnum(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if matches!(ch, '\'' | '\u{2019}' | '\u{2018}' | '`') {
            continue;
        }
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn strip_edition_groups(lower: &str) -> String {
    let mut out = String::with_capacity(lower.len());
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let open = bytes[i];
        let close = match open {
            b'(' => Some(b')'),
            b'[' => Some(b']'),
            _ => None,
        };
        if let Some(close_byte) = close
            && let Some(rel_end) = lower[i + 1..].find(close_byte as char)
        {
            let inner = &lower[i + 1..i + 1 + rel_end];
            if contains_any_keyword(inner, EDITION_KEYWORDS)
                && !crate::duplicates::contains_recording_variant(inner)
            {
                i += rel_end + 2;
                continue;
            }
        }
        let ch = lower[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_edition_dash_suffix(s: &str) -> &str {
    for sep in [" - ", " — ", " – "] {
        if let Some((head, tail)) = s.rsplit_once(sep)
            && !head.trim().is_empty()
            && crate::duplicates::has_balanced_groups(head.trim())
            && contains_any_keyword(tail, DASH_EDITION_KEYWORDS)
            && !crate::duplicates::contains_recording_variant(tail)
        {
            return head;
        }
    }
    s
}

/// Normalizes a track or album title by stripping common deluxe/remaster/single edition
/// markers and normalizing case, punctuation, and whitespace.
pub fn normalize_title(title: &str) -> String {
    let lower = title.trim().to_lowercase();
    let stripped = strip_edition_groups(&lower);
    let trimmed = strip_edition_dash_suffix(stripped.trim());
    collapse_alnum(trimmed)
}

/// Normalizes an artist name into a canonical primary-artist key, stripping featured-guest
/// suffixes and normalizing `&` to `and`.
pub fn normalize_artist(artist: &str) -> String {
    let lower = artist.trim().to_lowercase();
    let mut primary = lower.as_str();
    for marker in [
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " featuring ",
        " (feat.",
        " (ft.",
        " [feat.",
        " [ft.",
    ] {
        if let Some((head, _)) = primary.split_once(marker)
            && !head.trim().is_empty()
        {
            primary = head;
        }
    }
    let expanded = primary.replace('&', " and ");
    collapse_alnum(&expanded)
}

/// Normalized `(title, artist)` deduplication key (catches deluxe, remaster, and single copies).
pub fn title_artist_key(title: &str, artist: &str) -> String {
    let t = normalize_title(title);
    if t.is_empty() {
        return String::new();
    }
    let a = normalize_artist(artist);
    format!("{t}::{a}")
}

/// Normalized `(album, artist)` key. Empty when album is blank.
pub fn album_key(album: &str, artist: &str) -> String {
    let al = normalize_title(album);
    if al.is_empty() {
        return String::new();
    }
    let a = normalize_artist(artist);
    format!("{al}::{a}")
}

/// Updates a bounded recent-search list (newest first, case-insensitive deduplication).
pub fn remember_recent_search(recent: &mut Vec<String>, query: &str, limit: usize) -> bool {
    let query = query.trim();
    if query.is_empty() || limit == 0 || recent.first().is_some_and(|first| first == query) {
        return false;
    }
    recent.retain(|saved| !saved.eq_ignore_ascii_case(query));
    recent.insert(0, query.to_string());
    recent.truncate(limit);
    true
}

/// Current unix timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ── Persisted store ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RecentPlay {
    pub track_id: String,
    pub title_artist_key: String,
    pub artist_key: String,
    pub played_unix_secs: u64,
    pub skipped: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ArtistAffinity {
    pub score: f32,
    pub last_updated_unix_secs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RecentPlaysStore {
    pub version: u32,
    pub plays: VecDeque<RecentPlay>,
    pub artist_affinity: HashMap<String, ArtistAffinity>,
}

impl Default for RecentPlaysStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            plays: VecDeque::new(),
            artist_affinity: HashMap::new(),
        }
    }
}

impl RecentPlaysStore {
    /// Drops entries older than `RECENT_PLAY_TTL_SECS` and enforces ring-buffer bounds.
    pub fn prune(&mut self, now_unix_secs: u64) {
        let cutoff = now_unix_secs.saturating_sub(RECENT_PLAY_TTL_SECS);
        self.plays.retain(|entry| entry.played_unix_secs >= cutoff);
        while self.plays.len() > MAX_RECENT_PLAYS {
            self.plays.pop_front();
        }
        if self.artist_affinity.len() > MAX_ARTIST_AFFINITY {
            let mut keys: Vec<(String, u64, f32)> = self
                .artist_affinity
                .iter()
                .map(|(k, v)| (k.clone(), v.last_updated_unix_secs, v.score.abs()))
                .collect();
            keys.sort_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
            });
            let drop_n = self.artist_affinity.len() - MAX_ARTIST_AFFINITY;
            for (k, _, _) in keys.into_iter().take(drop_n) {
                self.artist_affinity.remove(&k);
            }
        }
    }
}

/// Default on-disk store path: `~/.local/state/lyra/recent-plays.json`.
pub fn default_store_path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .map(|d| d.join("lyra").join("recent-plays.json"))
}

// ── Listening history ───────────────────────────────────────────────────────

/// Classification of a playback outcome for artist affinity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayOutcome {
    Completed,
    FastSkip,
    NeutralSkip,
}

/// Classifies a playback transition into completed, rapid skip, or neutral skip.
///
/// Rapid skips are manual skips with `< 30s` or `< 25%` of duration played (unless >= 80% of
/// a short track was played, which counts as completed).
pub fn classify_outcome(listened_ms: u64, duration_ms: u64, skipped: bool) -> PlayOutcome {
    if !skipped {
        return PlayOutcome::Completed;
    }
    if duration_ms > 0 && listened_ms.saturating_mul(10) >= duration_ms.saturating_mul(8) {
        return PlayOutcome::Completed;
    }
    let under_time = listened_ms < FAST_SKIP_MAX_MS;
    let under_quarter = duration_ms > 0 && listened_ms.saturating_mul(4) < duration_ms;
    if under_time || under_quarter {
        return PlayOutcome::FastSkip;
    }
    if (duration_ms > 0 && listened_ms.saturating_mul(10) >= duration_ms.saturating_mul(6))
        || (duration_ms == 0 && listened_ms >= FAST_SKIP_MAX_MS)
    {
        return PlayOutcome::Completed;
    }
    PlayOutcome::NeutralSkip
}

/// Listening history and artist affinity backed by `recent-plays.json`.
#[derive(Clone, Debug, Default)]
pub struct Recommender {
    file: StateFile,
    store: RecentPlaysStore,
    dirty: bool,
}

impl Recommender {
    /// Creates a pure in-memory recommender (used in headless, mock, and unit tests).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Loads from the default XDG state path (`~/.local/state/lyra/recent-plays.json`).
    pub fn load_default() -> Self {
        match default_store_path() {
            Some(path) => Self::load_from(path),
            None => Self::in_memory(),
        }
    }

    /// Loads from a custom file path (and saves back to that path).
    pub fn load_from(path: PathBuf) -> Self {
        Self::load_from_at(path, now_unix_secs())
    }

    /// Loads from `path`, pruning entries older than 7 days relative to `now_unix_secs`.
    pub fn load_from_at(path: PathBuf, now_unix_secs: u64) -> Self {
        let (saved, file) = StateFile::open::<RecentPlaysStore>(path);
        let mut store = saved.unwrap_or_default();
        store.version = STORE_VERSION;
        store.prune(now_unix_secs);
        Self {
            file,
            store,
            dirty: false,
        }
    }

    /// Queues unsaved changes and returns the file, whose `write_queued` a worker then calls.
    pub fn queue_save(&mut self) -> Option<StateFile> {
        if !self.dirty || !self.file.on_disk() {
            return None;
        }
        self.dirty = false;
        self.file.queue(self.store.clone());
        Some(self.file.clone())
    }

    /// Saves everything before the app ends.
    pub fn flush(&mut self) {
        self.queue_save();
        if let Err(err) = self.file.write_queued() {
            log::warn!("couldn't save recent plays: {err}");
        }
    }

    pub fn recent_plays(&self) -> &VecDeque<RecentPlay> {
        &self.store.plays
    }

    pub fn artist_affinity_score_public(&self, artist: &str) -> f32 {
        let key = normalize_artist(artist);
        self.store
            .artist_affinity
            .get(&key)
            .map_or(0.0, |entry| entry.score)
    }

    #[cfg(test)]
    pub fn artist_affinity_score(&self, artist: &str) -> f32 {
        self.artist_affinity_score_public(artist)
    }

    /// Boosts artist affinity when the user favorites a track.
    pub fn note_favorite(&mut self, track: &Track, favorited: bool) {
        self.note_favorite_at(track, favorited, now_unix_secs());
    }

    pub fn note_favorite_at(&mut self, track: &Track, favorited: bool, now_unix_secs: u64) {
        if !favorited {
            return;
        }
        let ak = normalize_artist(&track.artist);
        if !ak.is_empty() {
            let entry = self.store.artist_affinity.entry(ak).or_default();
            entry.score = (entry.score + 3.0).clamp(-10.0, 20.0);
            entry.last_updated_unix_secs = now_unix_secs;
        }
        self.store.prune(now_unix_secs);
        self.dirty = true;
    }

    /// Records the outcome of playing a track (completion or skip).
    pub fn record_outcome(
        &mut self,
        track: &Track,
        listened_ms: u64,
        skipped: bool,
    ) -> PlayOutcome {
        self.record_outcome_at(track, listened_ms, skipped, now_unix_secs())
    }

    pub fn record_outcome_at(
        &mut self,
        track: &Track,
        listened_ms: u64,
        skipped: bool,
        now_unix_secs: u64,
    ) -> PlayOutcome {
        let outcome = classify_outcome(listened_ms, track.duration_ms, skipped);
        if track.id.trim().is_empty() {
            return outcome;
        }
        let artist_key = normalize_artist(&track.artist);
        self.store.plays.push_back(RecentPlay {
            track_id: track.id.clone(),
            title_artist_key: title_artist_key(&track.title, &track.artist),
            artist_key: artist_key.clone(),
            played_unix_secs: now_unix_secs,
            skipped: outcome == PlayOutcome::FastSkip,
        });
        if !artist_key.is_empty() {
            let change = match outcome {
                PlayOutcome::Completed => 1.5,
                PlayOutcome::FastSkip => -2.0,
                PlayOutcome::NeutralSkip => 0.25,
            };
            let entry = self.store.artist_affinity.entry(artist_key).or_default();
            entry.score = (entry.score + change).clamp(-10.0, 20.0);
            entry.last_updated_unix_secs = now_unix_secs;
        }

        self.store.prune(now_unix_secs);
        self.dirty = true;
        outcome
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_track(id: &str, title: &str, artist: &str, album: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            duration_ms: 200_000,
            ..Track::default()
        }
    }

    #[test]
    fn persisted_store_round_trips_prunes_old_entries_and_enforces_0600_permissions() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lyra");
        let path = dir.join("recent-plays.json");
        let base_time = 1_750_000_000u64;

        let mut rec = Recommender::load_from_at(path.clone(), base_time);
        // Push an entry that will be older than 7 days on reload.
        rec.record_outcome_at(
            &mk_track("old", "Old Song", "Old Artist", "Old Album"),
            200_000,
            false,
            base_time - RECENT_PLAY_TTL_SECS - 60,
        );
        // Push > MAX_RECENT_PLAYS fresh entries to exercise ring-buffer bounding.
        for i in 0..(MAX_RECENT_PLAYS + 25) {
            rec.record_outcome_at(
                &mk_track(
                    &format!("t-{i}"),
                    &format!("Song {i}"),
                    &format!("Artist {}", i % 10),
                    "Album",
                ),
                180_000,
                false,
                base_time + i as u64,
            );
        }
        rec.flush();

        // Atomic write must leave no temporary files behind.
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec!["recent-plays.json".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "state dir must be 0700");
            assert_eq!(file_mode, 0o600, "recent-plays.json must be 0600");
        }

        // Reloading prunes expired entries and keeps the latest MAX_RECENT_PLAYS entries.
        let reloaded = Recommender::load_from_at(path, base_time + 600);
        assert_eq!(reloaded.recent_plays().len(), MAX_RECENT_PLAYS);
        assert!(!reloaded.recent_plays().iter().any(|p| p.track_id == "old"));
        assert!(
            reloaded
                .recent_plays()
                .back()
                .is_some_and(|p| p.track_id == format!("t-{}", MAX_RECENT_PLAYS + 24))
        );
        assert!(reloaded.artist_affinity_score("Artist 0") > 0.0);
    }

    #[test]
    fn outcomes_and_favorites_move_the_artist_affinity_search_uses() {
        let now = 1_750_000_000u64;
        let mut rec = Recommender::in_memory();
        let loved = mk_track("fav-1", "Golden Hour", "Aurelie Vance", "Gardens");
        assert_eq!(
            rec.record_outcome_at(&loved, 195_000, false, now),
            PlayOutcome::Completed
        );
        assert_eq!(rec.artist_affinity_score("Aurelie Vance"), 1.5);
        rec.note_favorite_at(&loved, true, now + 1);
        assert_eq!(rec.artist_affinity_score("Aurelie Vance"), 4.5);
        rec.note_favorite_at(&loved, false, now + 2);
        assert_eq!(rec.artist_affinity_score("Aurelie Vance"), 4.5);

        // Under 30 seconds, then under a quarter of a 200-second song.
        let loud = mk_track("ap-1", "Noise 1", "Loud Band", "Vol 1");
        for listened_ms in [8_000, 40_000] {
            assert_eq!(
                rec.record_outcome_at(&loud, listened_ms, true, now + 10),
                PlayOutcome::FastSkip
            );
        }
        assert_eq!(rec.artist_affinity_score("Loud Band"), -4.0);
        assert_eq!(
            rec.record_outcome_at(&loud, 90_000, true, now + 20),
            PlayOutcome::NeutralSkip
        );
        assert_eq!(rec.artist_affinity_score("Loud Band"), -3.75);
        let skipped: Vec<_> = rec.recent_plays().iter().map(|p| p.skipped).collect();
        assert_eq!(skipped, [false, true, true, false]);
    }

    #[test]
    fn stores_from_0_6_keep_their_plays_and_artist_scores() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recent-plays.json");
        let now = 1_750_000_000u64;
        let old = serde_json::json!({
            "version": 1,
            "plays": [{
                "track_id": "1", "title_artist_key": "signal::neon tides",
                "artist_key": "neon tides", "genre_key": "electronic",
                "played_unix_secs": now, "skipped": false,
            }],
            "artist_affinity": {"neon tides": {
                "score": 4.5, "last_updated_unix_secs": now, "cooldown_until_unix_secs": now,
            }},
            "genre_affinity": {"electronic": 2.0},
        });
        std::fs::write(&path, old.to_string()).unwrap();
        let rec = Recommender::load_from_at(path, now);
        assert_eq!(rec.recent_plays().len(), 1);
        assert_eq!(rec.artist_affinity_score("Neon Tides"), 4.5);
    }

    #[test]
    fn edition_copies_share_a_key_and_other_recordings_do_not() {
        let key = title_artist_key("Starlight", "Kairo");
        for title in [
            "Starlight (Deluxe Edition)",
            "Starlight (2024 Remaster)",
            "Starlight - Single",
            "Starlight [Explicit]",
            "Starlight (Clean)",
        ] {
            assert_eq!(title_artist_key(title, "Kairo feat. Guest"), key, "{title}");
        }
        for title in ["Starlight (Live)", "Starlight (Remix)", "Starlight II"] {
            assert_ne!(title_artist_key(title, "Kairo"), key, "{title}");
        }
    }

    #[test]
    fn normalization_uses_word_boundaries_and_corrupt_recent_plays_backs_up() {
        assert_eq!(normalize_title("Show - Episode 1"), "show episode 1");
        assert_eq!(normalize_title("Show - Episode 2"), "show episode 2");
        assert_eq!(normalize_title("Theme - EP"), "theme");
        assert_eq!(
            normalize_title("Nocturne (Left Hand)"),
            "nocturne left hand"
        );
        assert_eq!(normalize_title("Act I (Monologue)"), "act i monologue");
        assert_eq!(normalize_title("Act I (Mono)"), "act i");
        assert_eq!(normalize_title("Starlight (2023 Remastered)"), "starlight");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recent-plays.json");
        let corrupt = b"{corrupt recent plays";
        std::fs::write(&path, corrupt).unwrap();

        let rec = Recommender::load_from_at(path.clone(), 1_767_225_600);
        assert!(rec.recent_plays().is_empty());
        let bak = dir.path().join("recent-plays.json.bak");
        assert!(
            bak.exists(),
            "corrupt recent-plays.json must back up to .bak"
        );
        assert_eq!(std::fs::read(&bak).unwrap(), corrupt);
    }
}
