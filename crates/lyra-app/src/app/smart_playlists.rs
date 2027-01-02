//! App state, rule-builder editor mutations, evaluation, playback, and Apple Music export
//! for Smart Playlists.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use lyra_core::{AudioTraits, Track};
use rune::TextEdit;

use super::{Load, Lyra, Page, playlist_save};
use crate::queue::Start;
use crate::smart_playlist::{
    EvalContext, MatchMode, RuleField, RuleOp, SmartLimit, SmartPlaylist, SmartRule, SmartSort,
};

const EVAL_CACHE_CAP: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SmartPlaylistEvalSummary {
    count: usize,
    total_ms: u64,
    traits: AudioTraits,
}

#[derive(Clone, Debug)]
struct SmartPlaylistEvalResult {
    tracks: Arc<[Track]>,
    summary: SmartPlaylistEvalSummary,
    revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExtraSourceSig {
    now_id: Option<String>,
    playlist_tracks: usize,
    album_tracks: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SmartEvalKey {
    playlist: SmartPlaylist,
    lib_ptr: usize,
    lib_len: usize,
    lib_first_id: String,
    lib_mid_id: String,
    lib_last_id: String,
    lib_gen: u64,
    library_epoch: u64,
    play_stats_rev: u64,
    favorites: Option<HashSet<String>>,
    extra_sig: ExtraSourceSig,
    now_bucket: u64,
}

impl SmartEvalKey {
    fn matches(&self, lookup: &SmartEvalLookup<'_>) -> bool {
        self.playlist == *lookup.playlist
            && self.lib_ptr == lookup.lib_ptr
            && self.lib_len == lookup.lib_len
            && self.lib_first_id.as_str() == lookup.lib_first_id
            && self.lib_mid_id.as_str() == lookup.lib_mid_id
            && self.lib_last_id.as_str() == lookup.lib_last_id
            && self.lib_gen == lookup.lib_gen
            && self.library_epoch == lookup.library_epoch
            && self.play_stats_rev == lookup.play_stats_rev
            && match &self.favorites {
                Some(favorites) => lookup.tracks_favorites && favorites == lookup.favorites,
                None => !lookup.tracks_favorites,
            }
            && self.extra_sig.now_id.as_deref() == lookup.extra_now_id
            && self.extra_sig.playlist_tracks == lookup.extra_playlist_tracks
            && self.extra_sig.album_tracks == lookup.extra_album_tracks
            && self.now_bucket == lookup.now_bucket
    }
}

struct SmartEvalLookup<'a> {
    playlist: &'a SmartPlaylist,
    lib_ptr: usize,
    lib_len: usize,
    lib_first_id: &'a str,
    lib_mid_id: &'a str,
    lib_last_id: &'a str,
    lib_gen: u64,
    library_epoch: u64,
    play_stats_rev: u64,
    tracks_favorites: bool,
    favorites: &'a HashSet<String>,
    extra_now_id: Option<&'a str>,
    extra_playlist_tracks: usize,
    extra_album_tracks: usize,
    now_bucket: u64,
}

#[derive(Clone, Debug)]
enum SmartEvalPayload {
    Count(usize),
    Tracks {
        tracks: Arc<[Track]>,
        summary: SmartPlaylistEvalSummary,
    },
}

#[derive(Clone, Debug)]
struct SmartEvalEntry {
    key: SmartEvalKey,
    payload: SmartEvalPayload,
    revision: u64,
}

#[derive(Default)]
pub(crate) struct SmartPlaylistEvalCache {
    entries: VecDeque<SmartEvalEntry>,
    next_revision: u64,
    #[cfg(test)]
    pub hits: u64,
    #[cfg(test)]
    pub misses: u64,
    #[cfg(test)]
    pub(crate) count_hits: u64,
    #[cfg(test)]
    pub(crate) count_misses: u64,
    #[cfg(test)]
    pub(crate) key_builds: u64,
    #[cfg(test)]
    pub(crate) summary_builds: u64,
    #[cfg(test)]
    pub(crate) legacy_track_clones: u64,
}

impl SmartPlaylistEvalCache {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn touch(&mut self, pos: usize) {
        if pos + 1 < self.entries.len()
            && let Some(item) = self.entries.remove(pos)
        {
            self.entries.push_back(item);
        }
    }

    fn get_tracks(&mut self, lookup: &SmartEvalLookup<'_>) -> Option<SmartPlaylistEvalResult> {
        let pos = self
            .entries
            .iter()
            .position(|entry| entry.key.matches(lookup))?;
        let result = match &self.entries.get(pos)?.payload {
            SmartEvalPayload::Tracks { tracks, summary } => SmartPlaylistEvalResult {
                tracks: Arc::clone(tracks),
                summary: *summary,
                revision: self.entries.get(pos)?.revision,
            },
            SmartEvalPayload::Count(_) => return None,
        };
        #[cfg(test)]
        {
            self.hits += 1;
        }
        self.touch(pos);
        Some(result)
    }

    fn get_count(&mut self, lookup: &SmartEvalLookup<'_>) -> Option<usize> {
        let pos = self
            .entries
            .iter()
            .position(|entry| entry.key.matches(lookup))?;
        let count = match &self.entries.get(pos)?.payload {
            SmartEvalPayload::Count(count) => *count,
            SmartEvalPayload::Tracks { summary, .. } => summary.count,
        };
        #[cfg(test)]
        {
            self.count_hits += 1;
        }
        self.touch(pos);
        Some(count)
    }

    fn insert_tracks(
        &mut self,
        key: SmartEvalKey,
        tracks: Arc<[Track]>,
        summary: SmartPlaylistEvalSummary,
    ) -> u64 {
        #[cfg(test)]
        {
            self.misses += 1;
            self.key_builds += 1;
        }
        self.entries.retain(|entry| !entry.key.eq(&key));
        if self.entries.len() >= EVAL_CACHE_CAP {
            self.entries.pop_front();
        }
        let revision = self.next_revision.wrapping_add(1);
        self.next_revision = revision;
        self.entries.push_back(SmartEvalEntry {
            key,
            payload: SmartEvalPayload::Tracks { tracks, summary },
            revision,
        });
        revision
    }

    fn insert_count(&mut self, key: SmartEvalKey, count: usize) {
        #[cfg(test)]
        {
            self.count_misses += 1;
            self.key_builds += 1;
        }
        self.entries.retain(|entry| !entry.key.eq(&key));
        if self.entries.len() >= EVAL_CACHE_CAP {
            self.entries.pop_front();
        }
        let revision = self.next_revision.wrapping_add(1);
        self.next_revision = revision;
        self.entries.push_back(SmartEvalEntry {
            key,
            payload: SmartEvalPayload::Count(count),
            revision,
        });
    }
}

fn smart_track_is_favorite(track: &Track, favorites: &HashSet<String>) -> bool {
    let id = track.id.trim();
    if id.is_empty() {
        return false;
    }
    favorites.contains(id)
        || track
            .cloud_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|cid| !cid.is_empty() && favorites.contains(cid))
}

fn smart_summary(tracks: &[Track]) -> SmartPlaylistEvalSummary {
    let total_ms: u64 = tracks.iter().map(|track| track.duration_ms).sum();
    let mut lossless = !tracks.is_empty();
    let mut hi_res = lossless;
    let mut atmos = lossless;
    let mut dolby_audio = lossless;
    for track in tracks {
        lossless &= track.traits.lossless;
        hi_res &= track.traits.hi_res_lossless;
        atmos &= track.traits.atmos;
        dolby_audio &= track.traits.dolby_audio;
    }
    SmartPlaylistEvalSummary {
        count: tracks.len(),
        total_ms,
        traits: AudioTraits {
            lossless,
            hi_res_lossless: hi_res,
            atmos,
            dolby_audio,
        },
    }
}

fn smart_now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn push_extra_pool_ref<'a>(
    pool: &mut Vec<&'a Track>,
    seen: &mut HashSet<&'a str>,
    favorites: &HashSet<String>,
    track: &'a Track,
) {
    if !track.id.is_empty()
        && smart_track_is_favorite(track, favorites)
        && seen.insert(track.id.as_str())
    {
        pool.push(track);
    }
}

fn smart_eval_key(lookup: &SmartEvalLookup<'_>) -> SmartEvalKey {
    SmartEvalKey {
        playlist: lookup.playlist.clone(),
        lib_ptr: lookup.lib_ptr,
        lib_len: lookup.lib_len,
        lib_first_id: lookup.lib_first_id.to_owned(),
        lib_mid_id: lookup.lib_mid_id.to_owned(),
        lib_last_id: lookup.lib_last_id.to_owned(),
        lib_gen: lookup.lib_gen,
        library_epoch: lookup.library_epoch,
        play_stats_rev: lookup.play_stats_rev,
        favorites: lookup.tracks_favorites.then(|| lookup.favorites.clone()),
        extra_sig: ExtraSourceSig {
            now_id: lookup.extra_now_id.map(str::to_owned),
            playlist_tracks: lookup.extra_playlist_tracks,
            album_tracks: lookup.extra_album_tracks,
        },
        now_bucket: lookup.now_bucket,
    }
}

/// Which inline picker tray is currently expanded inside the rule-builder modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RulePicker {
    Field(usize),
    Op(usize),
    Sort,
}

/// Editable draft for one rule row in [`SmartPlaylistEditor`].
#[derive(Clone, Debug)]
pub struct SmartRuleDraft {
    pub field: RuleField,
    pub op: RuleOp,
    pub value: TextEdit,
}

impl SmartRuleDraft {
    pub fn new(field: RuleField) -> Self {
        Self {
            field,
            op: field.default_op(),
            value: TextEdit::new(""),
        }
    }

    pub fn from_rule(rule: &SmartRule) -> Self {
        Self {
            field: rule.field,
            op: rule.op,
            value: TextEdit::new(&rule.value),
        }
    }

    pub fn to_rule(&self) -> SmartRule {
        SmartRule {
            field: self.field,
            op: self.op,
            value: if self.op.needs_value() {
                self.value.text.trim().to_string()
            } else {
                String::new()
            },
        }
    }
}

/// Modal editor state for creating or updating a [`SmartPlaylist`].
#[derive(Clone, Debug)]
pub struct SmartPlaylistEditor {
    /// `None` when creating a new smart playlist; `Some(id)` when editing an existing one.
    pub editing_id: Option<String>,
    pub name: TextEdit,
    pub description: TextEdit,
    pub match_mode: MatchMode,
    pub rules: Vec<SmartRuleDraft>,
    pub limit_enabled: bool,
    pub limit_max: TextEdit,
    pub limit_sort: SmartSort,
    pub limit_desc: bool,
    pub open_picker: Option<RulePicker>,
    pub error: Option<String>,
    pub validation_error: Option<String>,
}

impl SmartPlaylistEditor {
    pub fn new_empty() -> Self {
        Self {
            editing_id: None,
            name: TextEdit::new(""),
            description: TextEdit::new(""),
            match_mode: MatchMode::All,
            rules: vec![SmartRuleDraft::new(RuleField::Genre)],
            limit_enabled: false,
            limit_max: TextEdit::new("100"),
            limit_sort: SmartSort::DateAdded,
            limit_desc: true,
            open_picker: None,
            error: None,
            validation_error: None,
        }
    }

    pub fn from_playlist(sp: &SmartPlaylist) -> Self {
        let (limit_enabled, limit_max, limit_sort, limit_desc) = match &sp.limit {
            Some(lim) => (
                true,
                TextEdit::new(lim.max_tracks.to_string()),
                lim.sort_by,
                lim.descending,
            ),
            None => (false, TextEdit::new("100"), SmartSort::DateAdded, true),
        };
        Self {
            editing_id: Some(sp.id.clone()),
            name: TextEdit::new(sp.shown_name()),
            description: TextEdit::new(sp.shown_description()),
            match_mode: sp.match_mode,
            rules: sp.rules.iter().map(SmartRuleDraft::from_rule).collect(),
            limit_enabled,
            limit_max,
            limit_sort,
            limit_desc,
            open_picker: None,
            error: None,
            validation_error: None,
        }
    }

    /// Validates every draft rule before saving. Returns `Some(message)` on the first invalid rule.
    pub fn validate_rules(&self) -> Option<String> {
        for (idx, draft) in self.rules.iter().enumerate() {
            let rule = draft.to_rule();
            if let Some(msg) = rule.validate() {
                return Some(tr!("smart.rule_error", rule = idx + 1, error = msg));
            }
        }
        None
    }

    fn set_error(&mut self, msg: String) {
        self.error = Some(msg.clone());
        self.validation_error = Some(msg);
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.validation_error = None;
    }

    /// Converts the current draft into a [`SmartPlaylist`] for live preview or saving.
    pub fn to_smart_playlist(&self, id: String) -> SmartPlaylist {
        let limit = self.limit_enabled.then(|| {
            let max_tracks = self
                .limit_max
                .text
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|&n| n > 0)
                .unwrap_or(100);
            SmartLimit {
                max_tracks,
                sort_by: self.limit_sort,
                descending: self.limit_desc,
            }
        });
        SmartPlaylist {
            id,
            name: self.name.text.trim().to_string(),
            description: self.description.text.trim().to_string(),
            match_mode: self.match_mode,
            rules: self.rules.iter().map(SmartRuleDraft::to_rule).collect(),
            limit,
        }
    }
}

fn smart_playlist_uses_favorites(sp: &SmartPlaylist) -> bool {
    sp.rules.iter().any(|r| r.field == RuleField::Favorite)
}

fn smart_playlist_uses_date_added(sp: &SmartPlaylist) -> bool {
    sp.rules.iter().any(|r| r.field == RuleField::DateAddedDays)
}

impl Lyra {
    pub fn smart_playlist(&self, id: &str) -> Option<&SmartPlaylist> {
        self.smart_playlists.iter().find(|sp| sp.id == id)
    }

    pub(super) fn ensure_smart_playlist_sources(&mut self, id: &str) {
        self.load_library_songs();
        self.backfill_song_dates_from_albums();
        self.backfill_song_traits_from_albums();
        if let Some(sp) = self.smart_playlist(id).cloned() {
            self.ensure_favorites_for_smart_playlist(&sp);
        }
    }

    pub(super) fn ensure_favorites_for_smart_playlist(&mut self, sp: &SmartPlaylist) {
        if smart_playlist_uses_favorites(sp) && self.favorites.is_empty() {
            self.ensure_favorites_seeded();
        }
    }

    fn smart_eval_lookup<'a>(
        &'a self,
        sp: &'a SmartPlaylist,
        now_unix: u64,
    ) -> SmartEvalLookup<'a> {
        let songs = self.lib_songs.ready().map_or(&[][..], Vec::as_slice);
        let uses_favorites = smart_playlist_uses_favorites(sp);
        let tracks_favorites = uses_favorites || !self.favorites.is_empty();
        let now_bucket = if smart_playlist_uses_date_added(sp) {
            now_unix / 60
        } else {
            0
        };
        // Extra favourite tracks from `now`, playlists and albums enter the candidate pool
        // regardless of which rule fields the playlist uses, so their invalidation signature
        // is included whenever favourites are non-empty.
        let (extra_now_id, extra_playlist_tracks, extra_album_tracks) = if self.favorites.is_empty()
        {
            (None, 0, 0)
        } else {
            let playlist_tracks = self
                .playlists
                .values()
                .filter_map(Load::ready)
                .map(|playlist| playlist.tracks.len())
                .sum();
            let album_tracks = self
                .albums
                .values()
                .filter_map(Load::ready)
                .map(|album| album.tracks.len())
                .sum();
            (
                self.now.as_ref().map(|track| track.id.as_str()),
                playlist_tracks,
                album_tracks,
            )
        };
        SmartEvalLookup {
            playlist: sp,
            lib_ptr: songs.as_ptr() as usize,
            lib_len: songs.len(),
            lib_first_id: songs.first().map_or("", |track| track.id.as_str()),
            lib_mid_id: songs
                .get(songs.len() / 2)
                .map_or("", |track| track.id.as_str()),
            lib_last_id: songs.last().map_or("", |track| track.id.as_str()),
            lib_gen: self.lib_view_cache.borrow().generation(),
            library_epoch: self.library_epoch,
            play_stats_rev: self.play_stats.revision(),
            tracks_favorites,
            favorites: &self.favorites,
            extra_now_id,
            extra_playlist_tracks,
            extra_album_tracks,
            now_bucket,
        }
    }

    fn smart_playlist_track_pool_refs(&self) -> Vec<&Track> {
        let mut pool: Vec<&Track> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        if let Some(songs) = self.lib_songs.ready() {
            pool.reserve(songs.len());
            for track in songs {
                if track.id.is_empty() || seen.insert(track.id.as_str()) {
                    pool.push(track);
                }
            }
        }
        // Include any tracks favorited during this session that may not yet be in `lib_songs`.
        if !self.favorites.is_empty() {
            for track in self.now.iter() {
                push_extra_pool_ref(&mut pool, &mut seen, &self.favorites, track);
            }
            for playlist in self.playlists.values().filter_map(Load::ready) {
                for track in &playlist.tracks {
                    push_extra_pool_ref(&mut pool, &mut seen, &self.favorites, track);
                }
            }
            for album in self.albums.values().filter_map(Load::ready) {
                for track in &album.tracks {
                    push_extra_pool_ref(&mut pool, &mut seen, &self.favorites, track);
                }
            }
        }
        pool
    }

    fn smart_playlist_play_counts(&self, pool: &[&Track]) -> HashMap<String, u32> {
        let mut play_counts = self.play_stats.play_counts_snapshot();
        for track in pool {
            let id = track.id.trim();
            if !id.is_empty() {
                let count = self.play_stats.play_count(track);
                if count > 0 {
                    play_counts
                        .entry(id.to_string())
                        .and_modify(|existing| *existing = (*existing).max(count))
                        .or_insert(count);
                }
            }
        }
        play_counts
    }

    fn smart_playlist_extra_favorites(&self, pool: &[&Track]) -> Vec<String> {
        if self.favorites.is_empty() {
            return Vec::new();
        }
        pool.iter()
            .filter(|track| {
                let id = track.id.trim();
                !id.is_empty()
                    && !self.favorites.contains(id)
                    && track
                        .cloud_id
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|cid| !cid.is_empty() && self.favorites.contains(cid))
            })
            .map(|track| track.id.trim().to_string())
            .collect()
    }

    fn evaluate_smart_playlist_uncached(&self, sp: &SmartPlaylist, now_unix: u64) -> Vec<Track> {
        let pool_refs = self.smart_playlist_track_pool_refs();
        let pool: Vec<Track> = pool_refs.iter().map(|track| (*track).clone()).collect();
        let play_counts = self.smart_playlist_play_counts(&pool_refs);
        let extra_favs = self.smart_playlist_extra_favorites(&pool_refs);
        let merged;
        let favorites: &HashSet<String> = if extra_favs.is_empty() {
            &self.favorites
        } else {
            merged = {
                let mut merged = self.favorites.clone();
                merged.extend(extra_favs);
                merged
            };
            &merged
        };
        let ctx = EvalContext {
            favorites,
            play_counts: &play_counts,
            now_unix,
        };
        sp.evaluate(&pool, &ctx)
    }

    fn count_smart_playlist_matches(&self, sp: &SmartPlaylist, now_unix: u64) -> usize {
        let pool = self.smart_playlist_track_pool_refs();
        let play_counts = self.smart_playlist_play_counts(&pool);
        let extra_favs = self.smart_playlist_extra_favorites(&pool);
        let merged;
        let favorites: &HashSet<String> = if extra_favs.is_empty() {
            &self.favorites
        } else {
            merged = {
                let mut merged = self.favorites.clone();
                merged.extend(extra_favs);
                merged
            };
            &merged
        };
        let ctx = EvalContext {
            favorites,
            play_counts: &play_counts,
            now_unix,
        };
        let mut seen = HashSet::with_capacity(pool.len());
        let mut count = 0usize;
        for track in pool {
            if !track.id.is_empty() && !seen.insert(track.id.as_str()) {
                continue;
            }
            let matched = if sp.rules.is_empty() {
                true
            } else {
                match sp.match_mode {
                    MatchMode::All => sp.rules.iter().all(|rule| rule.matches(track, &ctx)),
                    MatchMode::Any => sp.rules.iter().any(|rule| rule.matches(track, &ctx)),
                }
            };
            if matched {
                count += 1;
            }
        }
        if let Some(limit) = &sp.limit {
            count = count.min(limit.max_tracks);
        }
        count
    }

    fn evaluate_smart_playlist_cached_result(&self, sp: &SmartPlaylist) -> SmartPlaylistEvalResult {
        let now_unix = smart_now_unix();
        let lookup = self.smart_eval_lookup(sp, now_unix);
        if let Some(result) = self.smart_playlist_cache.borrow_mut().get_tracks(&lookup) {
            return result;
        }
        let key = smart_eval_key(&lookup);
        let evaluated = self.evaluate_smart_playlist_uncached(sp, now_unix);
        let summary = smart_summary(&evaluated);
        #[cfg(test)]
        {
            self.smart_playlist_cache.borrow_mut().summary_builds += 1;
        }
        let tracks: Arc<[Track]> = Arc::from(evaluated);
        let revision =
            self.smart_playlist_cache
                .borrow_mut()
                .insert_tracks(key, Arc::clone(&tracks), summary);
        SmartPlaylistEvalResult {
            tracks,
            summary,
            revision,
        }
    }

    /// Evaluates `sp` against loaded library songs plus any session-favorited tracks in memory,
    /// using live [`crate::play_stats::PlayStats`] counts (including cross-ID catalog/library matches).
    /// Results are cached by `(playlist definition, library identity/generation, play_stats
    /// revision, favorites, extra-favourite sources)`; the UI uses
    /// [`Self::evaluate_smart_playlist_snapshot`] so cache hits share the matching tracks and
    /// precomputed summary without cloning or rescanning.
    pub fn evaluate_smart_playlist(&self, sp: &SmartPlaylist) -> Vec<Track> {
        let result = self.evaluate_smart_playlist_cached_result(sp);
        let tracks = result.tracks.to_vec();
        #[cfg(test)]
        {
            self.smart_playlist_cache.borrow_mut().legacy_track_clones += tracks.len() as u64;
        }
        tracks
    }

    /// Shared matching tracks plus precomputed `(count, total_duration_ms, traits, revision)`.
    pub fn evaluate_smart_playlist_snapshot(
        &self,
        sp: &SmartPlaylist,
    ) -> (Arc<[Track]>, usize, u64, AudioTraits, u64) {
        let result = self.evaluate_smart_playlist_cached_result(sp);
        (
            result.tracks,
            result.summary.count,
            result.summary.total_ms,
            result.summary.traits,
            result.revision,
        )
    }

    /// Count-only smart playlist evaluation for the rule-builder's live match preview.
    pub fn smart_playlist_match_count(&self, sp: &SmartPlaylist) -> usize {
        let now_unix = smart_now_unix();
        let lookup = self.smart_eval_lookup(sp, now_unix);
        if let Some(count) = self.smart_playlist_cache.borrow_mut().get_count(&lookup) {
            return count;
        }
        let key = smart_eval_key(&lookup);
        let count = self.count_smart_playlist_matches(sp, now_unix);
        self.smart_playlist_cache
            .borrow_mut()
            .insert_count(key, count);
        count
    }

    /// Drops cached smart-playlist evaluations, e.g. after an explicit external invalidation.
    pub fn invalidate_smart_playlist_cache(&mut self) {
        self.smart_playlist_cache.get_mut().clear();
    }

    // ── Editor lifecycle & mutations ────────────────────────────────────────

    pub fn open_new_smart_playlist_editor(&mut self) {
        self.menu = None;
        self.add_playlist = None;
        self.playlist_menu = None;
        self.new_playlist = None;
        self.fullscreen = false;
        self.load_library_songs();
        self.smart_playlist_editor = Some(SmartPlaylistEditor::new_empty());
    }

    pub fn open_edit_smart_playlist_editor(&mut self, id: &str) {
        let Some(sp) = self.smart_playlist(id).cloned() else {
            return;
        };
        self.menu = None;
        self.add_playlist = None;
        self.playlist_menu = None;
        self.new_playlist = None;
        self.fullscreen = false;
        self.load_library_songs();
        self.ensure_favorites_for_smart_playlist(&sp);
        self.smart_playlist_editor = Some(SmartPlaylistEditor::from_playlist(&sp));
    }

    pub fn close_smart_playlist_editor(&mut self) {
        self.smart_playlist_editor = None;
    }

    pub fn smart_editor_add_rule(&mut self) {
        if let Some(ed) = &mut self.smart_playlist_editor {
            ed.rules.push(SmartRuleDraft::new(RuleField::Title));
            ed.open_picker = None;
            ed.clear_error();
        }
    }

    pub fn smart_editor_remove_rule(&mut self, idx: usize) {
        if let Some(ed) = &mut self.smart_playlist_editor
            && idx < ed.rules.len()
        {
            ed.rules.remove(idx);
            ed.open_picker = None;
            ed.clear_error();
        }
    }

    pub fn smart_editor_set_field(&mut self, idx: usize, field: RuleField) {
        if let Some(ed) = &mut self.smart_playlist_editor
            && let Some(rule) = ed.rules.get_mut(idx)
        {
            rule.field = field;
            if !field.valid_ops().contains(&rule.op) {
                rule.op = field.default_op();
            }
            if field.is_boolean() {
                rule.value = TextEdit::new("");
            }
            ed.open_picker = None;
            ed.clear_error();
        }
    }

    pub fn smart_editor_set_op(&mut self, idx: usize, op: RuleOp) {
        if let Some(ed) = &mut self.smart_playlist_editor
            && let Some(rule) = ed.rules.get_mut(idx)
        {
            if rule.field.valid_ops().contains(&op) {
                rule.op = op;
                if !op.needs_value() {
                    rule.value = TextEdit::new("");
                }
            }
            ed.open_picker = None;
            ed.clear_error();
        }
    }

    pub fn smart_editor_set_match_mode(&mut self, mode: MatchMode) {
        if let Some(ed) = &mut self.smart_playlist_editor {
            ed.match_mode = mode;
            ed.open_picker = None;
        }
    }

    pub fn smart_editor_toggle_limit(&mut self) {
        if let Some(ed) = &mut self.smart_playlist_editor {
            ed.limit_enabled = !ed.limit_enabled;
            ed.open_picker = None;
            ed.clear_error();
        }
    }

    pub fn smart_editor_set_sort(&mut self, sort: SmartSort, desc: bool) {
        if let Some(ed) = &mut self.smart_playlist_editor {
            ed.limit_sort = sort;
            ed.limit_desc = desc;
            ed.open_picker = None;
        }
    }

    pub fn smart_editor_toggle_picker(&mut self, picker: RulePicker) {
        if let Some(ed) = &mut self.smart_playlist_editor {
            ed.open_picker = if ed.open_picker == Some(picker) {
                None
            } else {
                Some(picker)
            };
        }
    }

    // ── CRUD, playback & export ─────────────────────────────────────────────

    pub fn save_smart_playlist_editor(&mut self) {
        let Some(ed) = self.smart_playlist_editor.as_mut() else {
            return;
        };
        let name = ed.name.text.trim().to_string();
        if name.is_empty() {
            ed.set_error(tr!("smart.need_name").into());
            return;
        }
        if let Some(rule_err) = ed.validate_rules() {
            ed.set_error(rule_err);
            return;
        }
        if ed.limit_enabled {
            let valid = ed
                .limit_max
                .text
                .trim()
                .parse::<usize>()
                .ok()
                .is_some_and(|n| n > 0);
            if !valid {
                ed.set_error(tr!("smart.need_max").into());
                return;
            }
        }
        let ed = self
            .smart_playlist_editor
            .take()
            .expect("editor verified above");
        let is_edit = ed.editing_id.is_some();
        let id = ed
            .editing_id
            .clone()
            .unwrap_or_else(|| self.next_smart_playlist_id(&name));
        let playlist = ed.to_smart_playlist(id.clone());

        if let Some(existing) = self.smart_playlists.iter_mut().find(|sp| sp.id == id) {
            *existing = playlist;
        } else {
            self.smart_playlists.push(playlist);
        }
        self.smart_playlist_cache.get_mut().clear();
        match self.persist_smart_playlists() {
            Ok(()) => {
                self.go(Page::SmartPlaylist(id));
                self.show_toast(if is_edit {
                    tr!("smart.updated", name = name)
                } else {
                    tr!("smart.created", name = name)
                });
            }
            Err(err) => {
                log::warn!("smart playlists: {err}");
                self.go(Page::SmartPlaylist(id));
                self.show_error_toast(tr!("smart.save_failed", name = name, error = err));
            }
        }
    }

    pub fn delete_smart_playlist(&mut self, id: &str) {
        let Some(pos) = self.smart_playlists.iter().position(|sp| sp.id == id) else {
            return;
        };
        let removed = self.smart_playlists.remove(pos);
        self.last_deleted_smart_playlist = Some((pos, removed.clone()));
        self.smart_playlist_cache.get_mut().clear();
        let save_res = self.persist_smart_playlists();
        self.remove_history_pages(|p| matches!(p, Page::SmartPlaylist(have) if have == id));
        match save_res {
            Ok(()) => self.show_undo_toast(
                tr!("smart.deleted", name = removed.shown_name()),
                super::ToastAction::UndoDeleteSmartPlaylist,
            ),
            Err(err) => {
                log::warn!("smart playlists: {err}");
                self.show_error_toast(tr!(
                    "smart.deleted_unsaved",
                    name = removed.shown_name(),
                    error = err
                ));
            }
        }
    }

    /// Restores the most recently deleted Smart Playlist at its original index.
    pub fn undo_delete_smart_playlist(&mut self) -> bool {
        let Some((pos, sp)) = self.last_deleted_smart_playlist.take() else {
            return false;
        };
        if self
            .smart_playlists
            .iter()
            .any(|existing| existing.id == sp.id)
        {
            return false;
        }
        let idx = pos.min(self.smart_playlists.len());
        let id = sp.id.clone();
        let name = sp.shown_name().to_owned();
        self.smart_playlists.insert(idx, sp);
        self.smart_playlist_cache.get_mut().clear();
        match self.persist_smart_playlists() {
            Ok(()) => self.show_toast(tr!("smart.restored", name = name)),
            Err(err) => {
                log::warn!("smart playlists: {err}");
                self.show_error_toast(tr!("smart.restored_unsaved", name = name, error = err));
            }
        }
        self.go(Page::SmartPlaylist(id));
        true
    }

    pub fn play_smart_playlist(&mut self, id: &str, start: Start) {
        let Some(sp) = self.smart_playlist(id).cloned() else {
            return;
        };
        self.ensure_favorites_for_smart_playlist(&sp);
        let tracks = self.evaluate_smart_playlist(&sp);
        if tracks.is_empty() {
            self.show_info_toast(tr!("smart.no_matches_toast"));
            return;
        }
        self.play_tracks(tracks, start);
    }

    /// Exports the currently evaluated tracks of smart playlist `id` to a real Apple Music
    /// library playlist (chunked in batches of `<= 100` tracks), guarding against concurrent
    /// double-click exports and validating a non-empty returned playlist ID.
    pub fn export_smart_playlist_to_apple(&mut self, id: &str) {
        if self.export_busy {
            return;
        }
        if self.offline_mode {
            self.show_error_toast(tr!("smart.offline_export"));
            return;
        }
        let Some(sp) = self.smart_playlist(id).cloned() else {
            return;
        };
        self.ensure_favorites_for_smart_playlist(&sp);
        let tracks = self.evaluate_smart_playlist(&sp);
        if tracks.is_empty() {
            self.show_info_toast(tr!("smart.nothing_to_export"));
            return;
        }
        if !self.can_spawn() {
            self.show_error_toast(tr!("smart.export_busy"));
            return;
        }
        let name = sp.shown_name().to_owned();
        let desc = if sp.description.trim().is_empty() {
            Some(sp.summary())
        } else {
            Some(sp.shown_description().to_owned())
        };
        let title = name.clone();
        let count = tracks.len();
        self.export_busy = true;
        let uncertain_title = title.clone();
        self.spawn_playlist_create(
            "export smart playlist",
            tr!("smart.export_failed"),
            move |be, epoch| playlist_save::create(be, epoch, &name, desc.as_deref(), &tracks),
            move |s, outcome| {
                s.export_busy = false;
                match outcome {
                    playlist_save::SaveOutcome::Created(created, missing) => {
                        let created = *created;
                        s.playlists
                            .insert(created.id.clone(), Load::Ready(created.clone()));
                        s.session_playlists.retain(|p| p.id != created.id);
                        s.session_playlists.insert(0, created.clone());
                        if let Load::Ready(list) = &mut s.lib_playlists {
                            list.retain(|p| p.id != created.id);
                            list.insert(0, created);
                            s.playlist_order_cache.get_mut().clear();
                        }
                        s.library_changed();
                        s.startup.force_refresh = true;
                        s.load_library_playlists();
                        s.startup.force_refresh = false;
                        if let Some((list, err)) = missing {
                            s.offer_rest(list, &err);
                            return;
                        }
                        s.show_toast(tr_count!("smart.exported", count, title = title));
                    }
                    playlist_save::SaveOutcome::ResponseUncertain(err) => {
                        s.handle_playlist_create_uncertain(&uncertain_title, &err);
                    }
                }
            },
            |s| s.export_busy = false,
        );
    }

    fn next_smart_playlist_id(&mut self, name: &str) -> String {
        let slug: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug
            .split('-')
            .filter(|part| !part.is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join("-");
        let base = if slug.is_empty() {
            "smart-custom".to_string()
        } else {
            format!("smart-{slug}")
        };
        if !self.smart_playlists.iter().any(|sp| sp.id == base) {
            return base;
        }
        loop {
            self.smart_playlist_seq += 1;
            let candidate = format!("{base}-{}", self.smart_playlist_seq);
            if !self.smart_playlists.iter().any(|sp| sp.id == candidate) {
                return candidate;
            }
        }
    }

    fn persist_smart_playlists(&self) -> Result<(), String> {
        self.smart_playlist_file
            .save(&self.smart_playlists)
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    #[test]
    fn crud_playback_and_export_work_end_to_end() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();

        // Starter presets exist immediately.
        assert_eq!(app.smart_playlists.len(), 4);

        // Open editor, add rule, save, verify navigation and evaluation.
        app.open_new_smart_playlist_editor();
        assert!(app.lib_songs.ready().is_some());
        {
            let ed = app.smart_playlist_editor.as_mut().unwrap();
            ed.name = TextEdit::new("Electronic Hits");
            ed.rules[0].value = TextEdit::new("Electronic");
        }
        app.smart_editor_add_rule();
        app.smart_editor_set_field(1, RuleField::DolbyAtmos);
        app.smart_editor_set_op(1, RuleOp::IsTrue);
        app.smart_editor_toggle_limit();
        app.smart_editor_set_sort(SmartSort::Title, false);
        app.save_smart_playlist_editor();

        assert!(app.smart_playlist_editor.is_none());
        let Page::SmartPlaylist(id) = app.page.clone() else {
            panic!("expected Page::SmartPlaylist, got {:?}", app.page);
        };
        let sp = app.smart_playlist(&id).unwrap().clone();
        assert_eq!(sp.name, "Electronic Hits");
        let tracks = app.evaluate_smart_playlist(&sp);
        assert!(!tracks.is_empty());
        assert!(
            tracks
                .iter()
                .all(|t| t.genre.as_deref() == Some("Electronic") && t.traits.atmos)
        );

        // Playback queues evaluated playable tracks.
        let first_playable = tracks.iter().find(|t| t.playable()).unwrap().id.clone();
        app.play_smart_playlist(&id, Start::Play);
        assert_eq!(
            app.now.as_ref().map(|t| t.id.as_str()),
            Some(first_playable.as_str())
        );

        // Export creates a real library playlist and refreshes lib_playlists.
        let playlists_before = app.lib_playlists.ready().unwrap().len();
        app.export_smart_playlist_to_apple(&id);
        let playlists_after = app.lib_playlists.ready().unwrap();
        assert_eq!(playlists_after.len(), playlists_before + 1);
        assert!(playlists_after.iter().any(|p| p.title == "Electronic Hits"));

        // Deleting removes it and leaves the deleted page.
        app.delete_smart_playlist(&id);
        assert!(app.smart_playlist(&id).is_none());
        assert!(!matches!(&app.page, Page::SmartPlaylist(cur) if cur == &id));
    }

    #[test]
    fn blank_name_and_invalid_limit_keep_editor_open() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.open_new_smart_playlist_editor();
        app.save_smart_playlist_editor();
        assert!(app.smart_playlist_editor.is_some());
        assert!(app.smart_playlist_editor.as_ref().unwrap().error.is_some());

        app.smart_playlist_editor.as_mut().unwrap().name = TextEdit::new("Valid");
        app.smart_playlist_editor.as_mut().unwrap().rules[0].value = TextEdit::new("Pop");
        app.smart_editor_toggle_limit();
        app.smart_playlist_editor.as_mut().unwrap().limit_max = TextEdit::new("0");
        app.save_smart_playlist_editor();
        assert!(app.smart_playlist_editor.is_some());
        assert!(app.smart_playlist_editor.as_ref().unwrap().error.is_some());
    }

    #[test]
    fn blank_rule_validation_double_export_guard_delete_undo_and_eval_cache() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.load_library_songs();

        // 1. Blank text rule and invalid numeric rule keep editor open with validation_error.
        app.open_new_smart_playlist_editor();
        app.smart_playlist_editor.as_mut().unwrap().name = TextEdit::new("Strict");
        // Rule 0 is Genre with blank value -> rejected!
        app.save_smart_playlist_editor();
        assert!(app.smart_playlist_editor.is_some());
        assert!(
            app.smart_playlist_editor
                .as_ref()
                .unwrap()
                .validation_error
                .is_some()
        );

        app.smart_editor_set_field(0, RuleField::ReleaseYear);
        app.smart_playlist_editor.as_mut().unwrap().rules[0].value = TextEdit::new("not-a-year");
        app.save_smart_playlist_editor();
        assert!(app.smart_playlist_editor.is_some());
        assert!(
            app.smart_playlist_editor
                .as_ref()
                .unwrap()
                .validation_error
                .is_some()
        );

        // Fix rule and save cleanly.
        app.smart_playlist_editor.as_mut().unwrap().rules[0].value = TextEdit::new("2020");
        app.save_smart_playlist_editor();
        assert!(app.smart_playlist_editor.is_none());
        let Page::SmartPlaylist(id) = app.page.clone() else {
            panic!("expected SmartPlaylist page");
        };

        // 2. Delete and Undo restores at original position.
        let pos_before = app
            .smart_playlists
            .iter()
            .position(|sp| sp.id == id)
            .unwrap();
        app.delete_smart_playlist(&id);
        assert!(app.smart_playlist(&id).is_none());
        assert!(app.last_deleted_smart_playlist.is_some());
        assert!(app.undo_delete_smart_playlist());
        assert_eq!(
            app.smart_playlists.iter().position(|sp| sp.id == id),
            Some(pos_before)
        );
        assert!(app.last_deleted_smart_playlist.is_none());

        // 3. Double-export guard blocks overlapping exports while export_busy is true.
        app.sync = false;
        app.defer_spawns = true;
        app.export_smart_playlist_to_apple("smart-atmos");
        assert!(app.export_busy);
        assert_eq!(app.deferred_spawns.len(), 1);
        app.export_smart_playlist_to_apple("smart-atmos");
        assert_eq!(
            app.deferred_spawns.len(),
            1,
            "second export click while busy must be ignored"
        );
        let cb = app.deferred_spawns.remove(0);
        cb(&mut app);
        assert!(!app.export_busy);

        // 4. Persistence failure does NOT show "Created" toast.
        app.sync = true;
        app.defer_spawns = false;
        let dir = tempfile::tempdir().unwrap();
        // A folder can't be read as a file, so nothing may be saved there.
        app.smart_playlist_file = crate::smart_playlist::load(Some(dir.path().into())).1;
        app.open_new_smart_playlist_editor();
        {
            let ed = app.smart_playlist_editor.as_mut().unwrap();
            ed.name = TextEdit::new("Unwritable");
            ed.rules[0].value = TextEdit::new("Pop");
        }
        app.save_smart_playlist_editor();
        assert_eq!(
            app.toast.as_ref().map(|t| t.kind),
            Some(crate::app::ToastKind::Error)
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| !t.text.starts_with("Created")),
            "failed persist must not show Created toast"
        );

        // 5. Evaluation cache hits on repeated frames and invalidates on play_stats change.
        app.smart_playlist_cache.get_mut().clear();
        let sp = app.smart_playlist("smart-atmos").unwrap().clone();
        let first = app.evaluate_smart_playlist(&sp);
        let misses_1 = app.smart_playlist_cache.borrow().misses;
        let hits_1 = app.smart_playlist_cache.borrow().hits;
        let second = app.evaluate_smart_playlist(&sp);
        assert_eq!(first, second);
        assert_eq!(app.smart_playlist_cache.borrow().misses, misses_1);
        assert_eq!(app.smart_playlist_cache.borrow().hits, hits_1 + 1);

        let song0 = app.lib_songs.ready().unwrap()[0].clone();
        app.play_stats.record_play(&song0, 1_750_000_000);
        let _ = app.evaluate_smart_playlist(&sp);
        assert_eq!(
            app.smart_playlist_cache.borrow().misses,
            misses_1 + 1,
            "play_stats mutation must invalidate Smart Playlist eval cache"
        );
    }

    #[test]
    fn play_stats_sink_feeds_smart_playlist_play_count_rules() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.load_library_songs();

        let songs = app.lib_songs.ready().unwrap().clone();
        assert!(songs.len() >= 2);
        let played = songs[0].clone();

        let most_played = SmartPlaylist {
            id: "smart-played".into(),
            name: "Played At Least Once".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule {
                field: RuleField::PlayCount,
                op: RuleOp::GreaterThan,
                value: "0".into(),
            }],
            limit: Some(SmartLimit {
                max_tracks: 25,
                sort_by: SmartSort::PlayCount,
                descending: true,
            }),
        };

        assert!(app.evaluate_smart_playlist(&most_played).is_empty());

        app.play_stats.record_play(&played, 1_750_000_000);
        let matched = app.evaluate_smart_playlist(&most_played);
        assert!(
            matched.iter().any(|t| t.id == played.id),
            "SmartPlaylist PlayCount rule must reflect live PlayStats counts"
        );
    }

    #[test]
    fn favorite_songs_playlist_seeds_favorites_and_populates_smart_favorites() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use lyra_core::{
            Album, Artist, BrowseHome, Catalog, Genre, GenreDetail, Item, LibraryAdd, Lyrics,
            Playlist, RadioHome, SearchResults, Shelf,
        };

        struct FavTestCatalog {
            inner: lyra_core::mock::MockCatalog,
            fav_playlist: Playlist,
            library_songs: Vec<Track>,
            fav_fetches: AtomicUsize,
        }

        impl Catalog for FavTestCatalog {
            fn home(&self) -> lyra_core::Result<Vec<Shelf>> {
                self.inner.home()
            }
            fn browse(&self) -> lyra_core::Result<BrowseHome> {
                self.inner.browse()
            }
            fn genres(&self) -> lyra_core::Result<Vec<Genre>> {
                self.inner.genres()
            }
            fn genre(&self, id: &str) -> lyra_core::Result<GenreDetail> {
                self.inner.genre(id)
            }
            fn search(&self, q: &str) -> lyra_core::Result<SearchResults> {
                self.inner.search(q)
            }
            fn suggestions(&self, q: &str) -> lyra_core::Result<Vec<String>> {
                self.inner.suggestions(q)
            }
            fn add_to_library(&self, kind: LibraryAdd, id: &str) -> lyra_core::Result<()> {
                self.inner.add_to_library(kind, id)
            }
            fn image(&self, url: &str) -> lyra_core::Result<Vec<u8>> {
                self.inner.image(url)
            }
            fn album(&self, id: &str) -> lyra_core::Result<Album> {
                self.inner.album(id)
            }
            fn playlist(&self, id: &str) -> lyra_core::Result<Playlist> {
                if id == self.fav_playlist.id {
                    self.fav_fetches.fetch_add(1, Ordering::SeqCst);
                    // Apple's mark in the list is enough.
                    return Ok(Playlist {
                        is_favorites: false,
                        ..self.fav_playlist.clone()
                    });
                }
                self.inner.playlist(id)
            }
            fn artist(&self, id: &str) -> lyra_core::Result<Artist> {
                self.inner.artist(id)
            }
            fn lyrics(&self, track_id: &str) -> lyra_core::Result<Lyrics> {
                self.inner.lyrics(track_id)
            }
            fn library_playlists(&self) -> lyra_core::Result<Vec<Playlist>> {
                let mut list = self.inner.library_playlists()?;
                list.retain(|p| p.id != "pl-fav");
                // Header without embedded tracks, matching Apple's /v1/me/library/playlists.
                let mut header = self.fav_playlist.clone();
                header.tracks.clear();
                list.push(header);
                Ok(list)
            }
            fn library_albums(&self) -> lyra_core::Result<Vec<Album>> {
                self.inner.library_albums()
            }
            fn library_songs(&self, offset: usize) -> lyra_core::Result<Vec<Track>> {
                if offset == 0 && !self.library_songs.is_empty() {
                    return Ok(self.library_songs.clone());
                }
                self.inner.library_songs(offset)
            }
            fn recently_played(&self) -> lyra_core::Result<Vec<Item>> {
                self.inner.recently_played()
            }
            fn recently_added(&self) -> lyra_core::Result<Vec<Item>> {
                self.inner.recently_added()
            }
            fn library_artists(&self) -> lyra_core::Result<Vec<Artist>> {
                self.inner.library_artists()
            }
            fn library_artist(&self, id: &str) -> lyra_core::Result<Artist> {
                self.inner.library_artist(id)
            }
            fn made_for_you(&self) -> lyra_core::Result<Vec<Playlist>> {
                self.inner.made_for_you()
            }
            fn heavy_rotation(&self) -> lyra_core::Result<Vec<Item>> {
                self.inner.heavy_rotation()
            }
            fn radio(&self) -> lyra_core::Result<RadioHome> {
                self.inner.radio()
            }
        }

        // 1. Mock-shaped Favorite Songs playlist (`pl-fav`, "Favorite Songs") seeds favorites
        //    automatically when `lib_playlists` loads and guards against redundant fetches.
        let mock_cat = lyra_core::mock::MockCatalog::default();
        let mock_songs = mock_cat.library_songs(0).unwrap();
        let mock_fav_tracks = vec![mock_songs[0].clone(), mock_songs[1].clone()];
        let cat1 = Arc::new(FavTestCatalog {
            inner: mock_cat,
            fav_playlist: Playlist {
                id: "pl-fav".into(),
                title: "Favorite Songs".into(),
                is_library: true,
                in_library: true,
                tracks: mock_fav_tracks.clone(),
                ..Playlist::default()
            },
            library_songs: Vec::new(),
            fav_fetches: AtomicUsize::new(0),
        });
        let mut be1 = Backend::mock();
        be1.catalog = cat1.clone();
        let mut app1 = Lyra::new(be1, Saved::default());
        app1.sync = true;
        app1.load_library_songs();
        app1.load_library_playlists();

        assert_eq!(cat1.fav_fetches.load(Ordering::SeqCst), 1);
        assert!(app1.favorites.contains(&mock_fav_tracks[0].id));
        assert!(app1.favorites.contains(&mock_fav_tracks[1].id));

        // Calling again when already Load::Ready must not redundantly re-fetch.
        app1.maybe_load_favorite_songs_playlist();
        assert_eq!(cat1.fav_fetches.load(Ordering::SeqCst), 1);

        let sp = app1.smart_playlist("smart-favorites").unwrap().clone();
        let matched = app1.evaluate_smart_playlist(&sp);
        assert_eq!(matched.len(), 2);
        assert!(matched.iter().any(|t| t.id == mock_fav_tracks[0].id));
        assert!(matched.iter().any(|t| t.id == mock_fav_tracks[1].id));

        // 2. Live-shaped UK "Favourite Songs" playlist (`p.06aW...`) with catalog + cloud IDs
        //    is loaded on demand when opening `Page::SmartPlaylist("smart-favorites")`.
        let live_track_a = Track {
            id: "617154367".into(),
            cloud_id: Some("i.libFav1".into()),
            title: "Get Lucky".into(),
            artist: "Daft Punk".into(),
            in_library: true,
            ..Track::default()
        };
        let live_track_b = Track {
            id: "617154368".into(),
            cloud_id: Some("i.libFav2".into()),
            title: "Instant Crush".into(),
            artist: "Daft Punk".into(),
            in_library: true,
            ..Track::default()
        };
        let unfav_track = Track {
            id: "617154369".into(),
            title: "Touch".into(),
            artist: "Daft Punk".into(),
            in_library: true,
            ..Track::default()
        };
        let cat2 = Arc::new(FavTestCatalog {
            inner: lyra_core::mock::MockCatalog::default(),
            fav_playlist: Playlist {
                id: "p.06aW3b8".into(),
                title: "Favourite Songs".into(),
                is_library: true,
                in_library: true,
                tracks: vec![live_track_a.clone(), live_track_b.clone()],
                ..Playlist::default()
            },
            library_songs: vec![
                live_track_a.clone(),
                live_track_b.clone(),
                unfav_track.clone(),
            ],
            fav_fetches: AtomicUsize::new(0),
        });
        let mut be2 = Backend::mock();
        be2.catalog = cat2.clone();
        let mut app2 = Lyra::new(be2, Saved::default());
        app2.sync = true;
        // Pre-populate startup snapshot header in lib_playlists (no tracks yet).
        app2.lib_playlists = Load::Ready(vec![Playlist {
            id: "p.06aW3b8".into(),
            title: "Favourite Songs".into(),
            is_library: true,
            in_library: true,
            ..Playlist::default()
        }]);
        assert!(app2.favorites.is_empty());

        app2.go(Page::SmartPlaylist("smart-favorites".into()));
        assert_eq!(cat2.fav_fetches.load(Ordering::SeqCst), 1);
        assert!(app2.favorites.contains("617154367"));
        assert!(app2.favorites.contains("i.libFav1"));
        assert!(app2.favorites.contains("617154368"));
        assert!(app2.favorites.contains("i.libFav2"));

        let sp2 = app2.smart_playlist("smart-favorites").unwrap().clone();
        let matched2 = app2.evaluate_smart_playlist(&sp2);
        assert_eq!(matched2.len(), 2);
        assert!(matched2.iter().any(|t| t.id == "617154367"));
        assert!(matched2.iter().any(|t| t.id == "617154368"));
        assert!(!matched2.iter().any(|t| t.id == "617154369"));

        // 3. Apple's mark does it in any language, and a playlist that only has the title
        //    doesn't replace what it says.
        let cat4 = Arc::new(FavTestCatalog {
            inner: lyra_core::mock::MockCatalog::default(),
            fav_playlist: Playlist {
                id: "p.06aW3b8".into(),
                title: "Lieblingstitel".into(),
                is_library: true,
                is_favorites: true,
                tracks: vec![live_track_a.clone(), live_track_b.clone()],
                ..Playlist::default()
            },
            library_songs: vec![live_track_a.clone(), unfav_track.clone()],
            fav_fetches: AtomicUsize::new(0),
        });
        let mut be4 = Backend::mock();
        be4.catalog = cat4.clone();
        let mut app4 = Lyra::new(be4, Saved::default());
        app4.sync = true;
        app4.load_library_songs();
        app4.load_library_playlists();
        assert_eq!(cat4.fav_fetches.load(Ordering::SeqCst), 1);
        assert!(!app4.can_reorder("p.06aW3b8"));
        let sp4 = app4.smart_playlist("smart-favorites").unwrap().clone();
        // Also the favourite that isn't in the library.
        assert_eq!(app4.evaluate_smart_playlist(&sp4).len(), 2);
        let mine = Playlist {
            id: "p.mine".into(),
            title: "Favorite Songs".into(),
            is_library: true,
            tracks: vec![unfav_track.clone()],
            ..Playlist::default()
        };
        assert!(!app4.seed_favorites_from_playlist(&mine));
        assert!(!app4.favorites.contains("617154369"));

        // 4. `p.favorites` ID also seeds favorites even with a localized title.
        let mut app3 = Lyra::new(Backend::mock(), Saved::default());
        app3.sync = true;
        app3.seed_favorites_from_playlist(&Playlist {
            id: "p.favorites".into(),
            title: "Canciones favoritas".into(),
            is_library: true,
            tracks: vec![Track {
                id: "999111".into(),
                cloud_id: Some("i.esFav".into()),
                ..Track::default()
            }],
            ..Playlist::default()
        });
        assert!(app3.favorites.contains("999111"));
        assert!(app3.favorites.contains("i.esFav"));
    }

    #[test]
    fn smart_playlist_snapshot_cache_hits_skip_clones_summaries_and_legacy_api_still_compatible() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.load_library_songs();
        let sp = app.smart_playlist("smart-atmos").unwrap().clone();
        app.invalidate_smart_playlist_cache();

        let warm = app.evaluate_smart_playlist_snapshot(&sp);
        assert!(warm.1 > 0, "mock library should have Atmos matches");
        let (hits, misses, key_builds, summary_builds, legacy_clones) = {
            let cache = app.smart_playlist_cache.borrow();
            (
                cache.hits,
                cache.misses,
                cache.key_builds,
                cache.summary_builds,
                cache.legacy_track_clones,
            )
        };

        let frames = 12u64;
        for _ in 0..frames {
            let frame = app.evaluate_smart_playlist_snapshot(&sp);
            assert_eq!(frame.0.as_ref(), warm.0.as_ref());
            assert_eq!((frame.1, frame.2, frame.3), (warm.1, warm.2, warm.3));
        }
        {
            let cache = app.smart_playlist_cache.borrow();
            assert_eq!(cache.hits, hits + frames);
            assert_eq!(cache.misses, misses);
            assert_eq!(cache.key_builds, key_builds);
            assert_eq!(cache.summary_builds, summary_builds);
            assert_eq!(cache.legacy_track_clones, legacy_clones);
        }

        // The compatibility API still returns the same tracks, but deterministically clones the
        // matched tracks per call (the work the snapshot path avoids on steady UI frames).
        let legacy_before = app.smart_playlist_cache.borrow().legacy_track_clones;
        let legacy = app.evaluate_smart_playlist(&sp);
        assert_eq!(legacy.as_slice(), warm.0.as_ref());
        let legacy_per_frame = legacy.len() as u64;
        assert_eq!(
            app.smart_playlist_cache.borrow().legacy_track_clones,
            legacy_before + legacy_per_frame
        );
        assert!(legacy_per_frame > 0);
        let new_snapshot_clones_per_frame = 0u64;
        assert!(new_snapshot_clones_per_frame < legacy_per_frame);
    }

    #[test]
    fn smart_playlist_match_count_is_count_only_and_cached() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.load_library_songs();
        app.invalidate_smart_playlist_cache();
        let sp = SmartPlaylist {
            id: "preview".into(),
            name: "Electronic".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(
                RuleField::Genre,
                RuleOp::Contains,
                "Electronic",
            )],
            limit: None,
        };

        let first = app.smart_playlist_match_count(&sp);
        assert!(first > 0);
        {
            let cache = app.smart_playlist_cache.borrow();
            assert_eq!(cache.count_misses, 1);
            assert_eq!(cache.count_hits, 0);
            assert_eq!(cache.summary_builds, 0);
            assert_eq!(cache.legacy_track_clones, 0);
            assert_eq!(
                cache.misses, 0,
                "count-only path never populates track cache"
            );
        }
        let second = app.smart_playlist_match_count(&sp);
        assert_eq!(second, first);
        {
            let cache = app.smart_playlist_cache.borrow();
            assert_eq!(cache.count_misses, 1);
            assert_eq!(cache.count_hits, 1);
            assert_eq!(cache.summary_builds, 0);
            assert_eq!(cache.legacy_track_clones, 0);
        }
        let full = app.evaluate_smart_playlist(&sp);
        assert_eq!(full.len(), first);
        let count_hits_before = app.smart_playlist_cache.borrow().count_hits;
        assert_eq!(app.smart_playlist_match_count(&sp), first);
        assert_eq!(
            app.smart_playlist_cache.borrow().count_hits,
            count_hits_before + 1,
            "count lookup reuses the full entry's cached summary"
        );
    }

    #[test]
    fn smart_playlist_cache_invalidates_same_id_metadata_and_extra_sources_with_generation() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.lib_songs = Load::Ready(vec![
            Track {
                id: "a".into(),
                title: "One".into(),
                genre: Some("Rock".into()),
                ..Track::default()
            },
            Track {
                id: "b".into(),
                title: "Two".into(),
                genre: Some("Jazz".into()),
                ..Track::default()
            },
            Track {
                id: "c".into(),
                title: "Three".into(),
                genre: Some("Pop".into()),
                ..Track::default()
            },
        ]);
        let sp = SmartPlaylist {
            id: "sp-genre".into(),
            name: "Rock".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(RuleField::Genre, RuleOp::Contains, "Rock")],
            limit: None,
        };
        app.invalidate_smart_playlist_cache();
        let first = app.evaluate_smart_playlist_snapshot(&sp);
        assert_eq!(first.1, 1);
        assert_eq!(first.0[0].id, "a");

        // Same-ID metadata replacement with the same slice length/end ids: the caller updates
        // the shared library generation, and the cache must recompute tracks and summary.
        if let Load::Ready(songs) = &mut app.lib_songs {
            songs[0].genre = Some("Jazz".into());
            songs[1].genre = Some("Rock".into());
        }
        app.lib_view_cache.get_mut().clear();
        let second = app.evaluate_smart_playlist_snapshot(&sp);
        assert_eq!(second.1, 1);
        assert_eq!(second.0[0].id, "b");
        assert!(
            second.4 > first.4,
            "generation invalidation must allocate a new virtual-row revision"
        );

        // Extra favourite tracks in playlists/albums enter the pool even when the rule does not
        // use Favorite; same-length replacement invalidates through the updated generation.
        app.favorites.insert("extra1".into());
        app.favorites.insert("extra2".into());
        app.playlists.insert(
            "pl-extras".into(),
            Load::Ready(lyra_core::Playlist {
                id: "pl-extras".into(),
                title: "Extras".into(),
                is_library: true,
                in_library: true,
                tracks: vec![Track {
                    id: "extra1".into(),
                    title: "Rock Extra One".into(),
                    ..Track::default()
                }],
                ..lyra_core::Playlist::default()
            }),
        );
        let title_sp = SmartPlaylist {
            id: "sp-title".into(),
            name: "Rock title".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(RuleField::Title, RuleOp::Contains, "Rock")],
            limit: None,
        };
        app.invalidate_smart_playlist_cache();
        let before = app.evaluate_smart_playlist_snapshot(&title_sp);
        assert!(before.0.iter().any(|track| track.id == "extra1"));

        if let Some(Load::Ready(playlist)) = app.playlists.get_mut("pl-extras") {
            playlist.tracks[0] = Track {
                id: "extra2".into(),
                title: "Rock Extra Two".into(),
                ..Track::default()
            };
        }
        app.lib_view_cache.get_mut().clear();
        let after = app.evaluate_smart_playlist_snapshot(&title_sp);
        assert!(!after.0.iter().any(|track| track.id == "extra1"));
        assert!(after.0.iter().any(|track| track.id == "extra2"));

        // Playlist track-count changes are also covered by the cheap extra-source signature.
        if let Some(Load::Ready(playlist)) = app.playlists.get_mut("pl-extras") {
            playlist.tracks.push(Track {
                id: "extra3".into(),
                title: "Rock Extra Three".into(),
                ..Track::default()
            });
        }
        app.favorites.insert("extra3".into());
        let grown = app.evaluate_smart_playlist_snapshot(&title_sp);
        assert!(grown.0.iter().any(|track| track.id == "extra3"));
    }

    #[test]
    fn smart_playlist_cache_clears_on_edit_delete_undo_and_account_switch() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.load_library_songs();
        let sp = app.smart_playlist("smart-atmos").unwrap().clone();
        let _ = app.evaluate_smart_playlist_snapshot(&sp);
        assert!(!app.smart_playlist_cache.borrow().entries.is_empty());

        app.open_edit_smart_playlist_editor("smart-atmos");
        {
            let editor = app.smart_playlist_editor.as_mut().unwrap();
            editor.rules[0].field = RuleField::Genre;
            editor.rules[0].op = RuleOp::Contains;
            editor.rules[0].value = TextEdit::new("Electronic");
        }
        app.save_smart_playlist_editor();
        assert!(
            app.smart_playlist_cache.borrow().entries.is_empty(),
            "saving an edited definition must clear cached evaluations"
        );
        let edited = app.smart_playlist("smart-atmos").unwrap().clone();
        let _ = app.evaluate_smart_playlist_snapshot(&edited);
        assert!(!app.smart_playlist_cache.borrow().entries.is_empty());

        app.delete_smart_playlist("smart-atmos");
        assert!(app.smart_playlist_cache.borrow().entries.is_empty());
        assert!(app.undo_delete_smart_playlist());
        assert!(app.smart_playlist_cache.borrow().entries.is_empty());

        let restored = app.smart_playlist("smart-atmos").unwrap().clone();
        let _ = app.evaluate_smart_playlist_snapshot(&restored);
        assert!(!app.smart_playlist_cache.borrow().entries.is_empty());
        app.reload_for_account();
        assert!(
            app.smart_playlist_cache.borrow().entries.is_empty(),
            "account switch must clear cached smart-playlist evaluations"
        );
    }

    #[test]
    #[ignore = "headless deterministic smart playlist legacy vs cached snapshot benchmark"]
    fn bench_smart_playlist_legacy_vs_cached_snapshot() {
        use std::time::Instant;

        let tracks: Vec<Track> = (0..2_000)
            .map(|i| Track {
                id: format!("bench-{i}"),
                title: format!("Benchmark Track {i}"),
                artist: format!("Artist {}", i % 30),
                duration_ms: 180_000 + (i as u64 % 40) * 1000,
                traits: AudioTraits {
                    lossless: i % 2 == 0,
                    hi_res_lossless: i % 4 == 0,
                    atmos: i % 5 == 0,
                    dolby_audio: false,
                },
                ..Track::default()
            })
            .collect();
        let sp = SmartPlaylist {
            id: "bench-smart".into(),
            name: "Bench".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(RuleField::DolbyAtmos, RuleOp::IsTrue, "")],
            limit: None,
        };
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.lib_songs = Load::Ready(tracks);
        app.invalidate_smart_playlist_cache();
        let _ = app.evaluate_smart_playlist_snapshot(&sp);

        let frames = 200;
        let started = Instant::now();
        let mut legacy_checksum = 0usize;
        for _ in 0..frames {
            let matched = app.evaluate_smart_playlist(&sp);
            let total_ms: u64 = matched.iter().map(|track| track.duration_ms).sum();
            legacy_checksum = legacy_checksum.wrapping_add(matched.len() + total_ms as usize);
        }
        let legacy_ms = started.elapsed().as_secs_f64() * 1000.0;

        let started = Instant::now();
        let mut snapshot_checksum = 0usize;
        for _ in 0..frames {
            let (matched, count, total_ms, _traits, _revision) =
                app.evaluate_smart_playlist_snapshot(&sp);
            snapshot_checksum =
                snapshot_checksum.wrapping_add(count + matched.len() + total_ms as usize);
        }
        let snapshot_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(legacy_checksum, snapshot_checksum);
        println!(
            "smart-playlist {frames} frames: legacy={legacy_ms:.2}ms cached_snapshot={snapshot_ms:.2}ms"
        );
    }
}
