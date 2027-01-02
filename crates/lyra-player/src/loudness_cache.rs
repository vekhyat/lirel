//! Persistent LRU cache of measured EBU R128 loudness (`(integrated_lufs, peak, coverage)`)
//! per mix of a song (see [`key`]).
//!
//! Stored at `~/.local/state/lyra/loudness-cache.json` with owner-only `0700` directory and
//! atomic `O_EXCL` `0600` file writes, bounded to [`DEFAULT_CAPACITY`] entries.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lyra_audio::{ChannelLayout, Mix};
use lyra_core::files;
use serde::{Deserialize, Serialize};

/// Maximum number of track loudness measurements retained on disk.
pub const DEFAULT_CAPACITY: usize = 5_000;
/// On-disk schema version. v0/v1 could contain partial-seek snippets, v2 did not say which mix of
/// a song it measured, v3 kept one level for every Atmos rendering (stereo downmix, binaural,
/// discrete 5.1/7.1), and v4 did not record whether a measurement covered the whole track from
/// its start to natural EOF. v3 loads keeping its unambiguous entries, v4 loads keeping all
/// entries, and both clear completion provenance; older versions are ignored and rebuilt.
pub const CACHE_SCHEMA_VERSION: u32 = 5;

/// The key of one of a song's mixes and render layouts. Dolby Atmos renders to different channel
/// layouts with levels that can differ, so each gets its own entry; other mixes keep their
/// existing keys so their cached levels survive.
pub(crate) fn key(track_id: &str, mix: Mix, layout: ChannelLayout) -> String {
    match mix {
        Mix::Stereo => track_id.to_owned(),
        Mix::Atmos => {
            let render = match layout {
                ChannelLayout::Stereo => "stereo",
                ChannelLayout::Binaural => "binaural",
                ChannelLayout::Surround51 => "5.1",
                ChannelLayout::Surround71 => "7.1",
            };
            format!("{track_id}:atmos:{render}")
        }
        Mix::DolbyAudio => format!("{track_id}:dolby-audio"),
        Mix::DolbyAudioInStereo => format!("{track_id}:dolby-audio-stereo"),
        Mix::Binaural => format!("{track_id}:binaural"),
    }
}

/// Whether `key` is a v3 entry that stored one ambiguous level for all Atmos renderings.
fn legacy_ambiguous_atmos_key(key: &str) -> bool {
    key.ends_with(":atmos")
}

fn default_coverage() -> f32 {
    1.0
}

/// One cached track measurement.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoudnessEntry {
    /// EBU R128 integrated loudness in LUFS.
    pub integrated_lufs: f32,
    /// Maximum linear sample peak amplitude (`1.0` = 0 dBFS).
    pub peak: f32,
    /// Fraction of track duration covered by this measurement (`0.0..=1.0`).
    #[serde(default = "default_coverage")]
    pub coverage: f32,
    /// Whether this measurement was proven to span the entire track from its start to natural
    /// EOF. Missing or legacy evidence defaults to `false`.
    #[serde(default)]
    pub complete: bool,
    /// Monotonic access tick used for LRU eviction.
    #[serde(default)]
    pub last_used: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CacheFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: HashMap<String, LoudnessEntry>,
}

/// Default on-disk location: `$XDG_STATE_HOME/lyra/loudness-cache.json` (or
/// `~/.local/state/lyra/loudness-cache.json`).
pub fn default_cache_path() -> PathBuf {
    let base = dirs::state_dir().unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".local")
            .join("state")
    });
    base.join("lyra").join("loudness-cache.json")
}

/// Serializes sync and async loudness cache writes so concurrent threads cannot reorder
/// renames, and preserves dirty state across write failures so subsequent calls retry.
#[derive(Default)]
pub struct CacheSaver {
    io_lock: Mutex<()>,
    in_flight: AtomicBool,
}

impl CacheSaver {
    /// Persists any unsaved mutations synchronously under the serialized I/O lock.
    /// On error, the cache remains dirty so a later save retries cleanly.
    pub fn save_sync(&self, cache: &Mutex<LoudnessCache>) -> std::io::Result<()> {
        let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let snapshot = {
                let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.snapshot_for_save()
            };
            let Some((path, bytes, rev)) = snapshot else {
                return Ok(());
            };
            files::write_private(&path, &bytes)?;
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.mark_saved(rev);
            if !guard.is_dirty() {
                return Ok(());
            }
        }
    }

    /// Triggers at most one background writer thread to flush unsaved mutations in order.
    pub fn save_async(self: &Arc<Self>, cache: &Arc<Mutex<LoudnessCache>>) {
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.is_dirty() {
                return;
            }
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let saver = self.clone();
        let cache = cache.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("lyra-loudness-save".into())
            .spawn(move || saver.run_async_loop(&cache))
        {
            self.in_flight.store(false, Ordering::Release);
            log::warn!("loudness cache save thread spawn failed: {e}");
        }
    }

    fn run_async_loop(&self, cache: &Mutex<LoudnessCache>) {
        loop {
            if let Err(e) = self.save_sync(cache) {
                log::warn!("loudness cache save failed: {e}");
                self.in_flight.store(false, Ordering::Release);
                return;
            }
            self.in_flight.store(false, Ordering::Release);
            let still_dirty = cache.lock().unwrap_or_else(|e| e.into_inner()).is_dirty();
            if !still_dirty
                || self
                    .in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                return;
            }
        }
    }
}

/// Bounded LRU store mapping track IDs to measured `(integrated_lufs, peak)`.
pub struct LoudnessCache {
    path: Option<PathBuf>,
    capacity: usize,
    clock: u64,
    entries: HashMap<String, LoudnessEntry>,
    revision: u64,
    saved_revision: u64,
}

impl Default for LoudnessCache {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl LoudnessCache {
    /// Creates an in-memory-only cache (no disk I/O), useful for unit tests.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            capacity: DEFAULT_CAPACITY,
            clock: 0,
            entries: HashMap::new(),
            revision: 0,
            saved_revision: 0,
        }
    }

    /// Loads the default system loudness cache from `~/.local/state/lyra/loudness-cache.json`.
    pub fn system() -> Self {
        Self::open(default_cache_path())
    }

    /// Loads a cache backed by `path` with [`DEFAULT_CAPACITY`].
    pub fn open(path: PathBuf) -> Self {
        Self::open_with_capacity(path, DEFAULT_CAPACITY)
    }

    /// Loads a cache backed by `path` bounded to `capacity` entries.
    pub fn open_with_capacity(path: PathBuf, capacity: usize) -> Self {
        let capacity = capacity.max(1);
        files::tighten(&path);
        let mut migrated = false;
        let loaded = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<CacheFile>(&bytes) {
                Ok(file) if file.version == CACHE_SCHEMA_VERSION => file.entries,
                Ok(file) if file.version == 4 => {
                    migrated = true;
                    log::info!(
                        "migrating loudness cache schema v4 to v{}: clearing unproven completion flags",
                        CACHE_SCHEMA_VERSION
                    );
                    file.entries
                        .into_iter()
                        .map(|(id, mut entry)| {
                            entry.complete = false;
                            (id, entry)
                        })
                        .collect()
                }
                Ok(file) if file.version == 3 => {
                    migrated = true;
                    log::info!(
                        "migrating loudness cache schema v3 to v{}: keeping other mixes, dropping ambiguous Atmos entries, and clearing unproven completion flags",
                        CACHE_SCHEMA_VERSION
                    );
                    file.entries
                        .into_iter()
                        .filter(|(id, _)| !legacy_ambiguous_atmos_key(id))
                        .map(|(id, mut entry)| {
                            entry.complete = false;
                            (id, entry)
                        })
                        .collect()
                }
                Ok(file) => {
                    log::info!(
                        "ignoring legacy loudness cache schema v{} (expected v{}); rebuilding cleanly",
                        file.version,
                        CACHE_SCHEMA_VERSION
                    );
                    HashMap::new()
                }
                Err(e) => {
                    log::warn!("loudness cache corrupt, starting fresh: {e}");
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                log::warn!("loudness cache unreadable, starting fresh: {e}");
                HashMap::new()
            }
        };
        let mut cache = Self {
            path: Some(path),
            capacity,
            clock: 0,
            entries: HashMap::with_capacity(loaded.len().min(capacity)),
            // A migrated file must be rewritten even without new measurements.
            revision: u64::from(migrated),
            saved_revision: 0,
        };
        for (id, entry) in loaded {
            if !id.is_empty() && valid_measurement(entry.integrated_lufs, entry.peak) {
                cache.clock = cache.clock.max(entry.last_used);
                let coverage = if entry.coverage.is_finite() {
                    entry.coverage.clamp(0.0, 1.0)
                } else {
                    1.0
                };
                cache.entries.insert(
                    id,
                    LoudnessEntry {
                        integrated_lufs: entry.integrated_lufs,
                        peak: entry.peak.clamp(0.0, 4.0),
                        coverage,
                        complete: entry.complete,
                        last_used: entry.last_used,
                    },
                );
            }
        }
        cache.evict_excess();
        cache
    }

    /// Looks up `(integrated_lufs, peak)` for `track_id`, bumping its LRU recency.
    pub fn get(&mut self, track_id: &str) -> Option<(f32, f32)> {
        let entry = self.entries.get_mut(track_id)?;
        self.clock = self.clock.saturating_add(1);
        entry.last_used = self.clock;
        Some((entry.integrated_lufs, entry.peak))
    }

    /// Returns the stored coverage ratio (`0.0..=1.0`) for `track_id`, if present.
    pub fn coverage(&self, track_id: &str) -> Option<f32> {
        self.entries.get(track_id).map(|e| e.coverage)
    }

    /// Whether `track_id` has a persisted, explicitly proven full-track measurement.
    pub fn is_complete(&self, track_id: &str) -> bool {
        self.entries.get(track_id).is_some_and(|e| e.complete)
    }

    /// Returns whether `track_id` already has a cached measurement without mutating LRU order.
    pub fn contains(&self, track_id: &str) -> bool {
        self.entries.contains_key(track_id)
    }

    /// Number of entries currently stored in the cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True when in-memory mutations have not yet been durably flushed to disk.
    pub fn is_dirty(&self) -> bool {
        self.path.is_some() && self.revision > self.saved_revision
    }

    /// Records or updates a full-coverage `(integrated_lufs, peak)` measurement for `track_id`.
    pub fn record(&mut self, track_id: impl Into<String>, integrated_lufs: f32, peak: f32) -> bool {
        self.record_with_coverage(track_id, integrated_lufs, peak, 1.0)
    }

    /// Records or updates `(integrated_lufs, peak)` with its measured duration coverage ratio
    /// (`0.0..=1.0`). Never overwrites an existing higher-coverage measurement with a lower-coverage
    /// snippet. This entry has no completion provenance. Returns `true` if the measurement was
    /// accepted.
    pub fn record_with_coverage(
        &mut self,
        track_id: impl Into<String>,
        integrated_lufs: f32,
        peak: f32,
        coverage: f32,
    ) -> bool {
        self.record_with_provenance(track_id, integrated_lufs, peak, coverage, false)
    }

    /// Records or updates `(integrated_lufs, peak)` with its measured coverage and explicit
    /// completion provenance. Callers may set `complete` only after proving the measurement
    /// started at zero and covered the whole track to natural EOF. A proven complete measurement
    /// always supersedes an incomplete one, while an incomplete measurement can never downgrade a
    /// complete one. Returns `true` if the measurement was accepted.
    pub(crate) fn record_with_provenance(
        &mut self,
        track_id: impl Into<String>,
        integrated_lufs: f32,
        peak: f32,
        coverage: f32,
        complete: bool,
    ) -> bool {
        let id = track_id.into();
        if id.is_empty() || !valid_measurement(integrated_lufs, peak) || !coverage.is_finite() {
            return false;
        }
        let coverage = coverage.clamp(0.0, 1.0);
        if let Some(existing) = self.entries.get(&id) {
            if existing.complete && !complete {
                return false;
            }
            if existing.complete == complete && existing.coverage > coverage + 1e-3 {
                return false;
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(
            id,
            LoudnessEntry {
                integrated_lufs,
                peak: peak.clamp(0.0, 4.0),
                coverage,
                complete,
                last_used: self.clock,
            },
        );
        self.evict_excess();
        self.revision = self.revision.saturating_add(1);
        true
    }

    /// Atomically persists the cache to disk with `0700` dir and `O_EXCL` `0600` temp file.
    /// Keeps the cache dirty on error so a later save retries cleanly.
    pub fn save(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            self.saved_revision = self.revision;
            return Ok(());
        };
        if !self.is_dirty() && path.exists() {
            return Ok(());
        }
        let payload = CacheFile {
            version: CACHE_SCHEMA_VERSION,
            entries: self.entries.clone(),
        };
        let json = serde_json::to_vec(&payload)
            .map_err(|e| std::io::Error::other(format!("loudness cache encode: {e}")))?;
        files::write_private(path, &json)?;
        self.saved_revision = self.revision;
        Ok(())
    }

    /// Builds an immutable snapshot `(path, bytes, revision)` for writing off the mutex without
    /// clearing dirty state until [`Self::mark_saved`] confirms the disk write succeeded.
    pub fn snapshot_for_save(&self) -> Option<(PathBuf, Vec<u8>, u64)> {
        let path = self.path.clone()?;
        if self.revision <= self.saved_revision {
            return None;
        }
        let payload = CacheFile {
            version: CACHE_SCHEMA_VERSION,
            entries: self.entries.clone(),
        };
        let json = serde_json::to_vec(&payload).ok()?;
        Some((path, json, self.revision))
    }

    /// Marks `revision` as durably saved on disk after [`files::write_private`] succeeds.
    pub fn mark_saved(&mut self, revision: u64) {
        self.saved_revision = self.saved_revision.max(revision);
    }

    fn evict_excess(&mut self) {
        if self.entries.len() <= self.capacity {
            return;
        }
        let excess = self.entries.len() - self.capacity;
        let mut order: Vec<(u64, String)> = self
            .entries
            .iter()
            .map(|(id, e)| (e.last_used, id.clone()))
            .collect();
        order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, id) in order.into_iter().take(excess) {
            self.entries.remove(&id);
        }
    }
}

fn valid_measurement(lufs: f32, peak: f32) -> bool {
    lufs.is_finite()
        && (-70.0..=10.0).contains(&lufs)
        && peak.is_finite()
        && (0.0..=4.0).contains(&peak)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lyra-loudness-cache-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn binaural_mix_has_its_own_key_without_changing_other_mixes() {
        assert_eq!(key("42", Mix::Stereo, ChannelLayout::Stereo), "42");
        assert_eq!(
            key("42", Mix::Atmos, ChannelLayout::Surround51),
            "42:atmos:5.1"
        );
        assert_eq!(
            key("42", Mix::DolbyAudio, ChannelLayout::Surround51),
            "42:dolby-audio"
        );
        assert_eq!(
            key("42", Mix::DolbyAudioInStereo, ChannelLayout::Stereo),
            "42:dolby-audio-stereo"
        );
        assert_eq!(
            key("42", Mix::Binaural, ChannelLayout::Stereo),
            "42:binaural"
        );
        // Pre-rendered binaural AAC is distinct from the binaural rendering of Atmos.
        assert_eq!(
            key("42", Mix::Atmos, ChannelLayout::Binaural),
            "42:atmos:binaural"
        );
        assert_ne!(
            key("42", Mix::Binaural, ChannelLayout::Stereo),
            key("42", Mix::Atmos, ChannelLayout::Binaural)
        );
        let mut cache = LoudnessCache::in_memory();
        assert!(cache.record(key("42", Mix::Stereo, ChannelLayout::Stereo), -14.0, 0.9));
        assert!(cache.record(key("42", Mix::Binaural, ChannelLayout::Stereo), -20.0, 0.8));
        assert_eq!(
            cache.get(&key("42", Mix::Stereo, ChannelLayout::Stereo)),
            Some((-14.0, 0.9))
        );
        assert_eq!(
            cache.get(&key("42", Mix::Binaural, ChannelLayout::Stereo)),
            Some((-20.0, 0.8))
        );
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn save_load_round_trip_and_unix_permissions() {
        let dir = temp_cache_dir("roundtrip");
        let path = dir.join("nested").join("loudness-cache.json");

        let mut cache = LoudnessCache::open(path.clone());
        assert!(cache.is_empty());
        assert!(cache.record_with_provenance("track-1", -14.2, 0.98, 0.98, true));
        assert!(cache.record("track-2", -19.5, 0.65));
        assert!(!cache.record("", -14.0, 0.5));
        assert!(!cache.record("nan", f32::NAN, 0.5));
        assert!(!cache.record("quiet", -85.0, 0.01));
        assert_eq!(cache.len(), 2);

        cache.save().expect("save loudness cache");
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let parent_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(parent_mode, 0o700, "dir must be 0700");
            assert_eq!(file_mode, 0o600, "cache file must be 0600");
        }

        let mut reloaded = LoudnessCache::open(path.clone());
        assert!(
            !reloaded.is_dirty(),
            "clean v5 load must not require a save"
        );
        assert_eq!(reloaded.len(), 2);
        let (l1, p1) = reloaded.get("track-1").expect("track-1 present");
        assert!((l1 - (-14.2)).abs() < 1e-4);
        assert!((p1 - 0.98).abs() < 1e-4);
        assert!(reloaded.is_complete("track-1"));
        let (l2, p2) = reloaded.get("track-2").expect("track-2 present");
        assert!((l2 - (-19.5)).abs() < 1e-4);
        assert!((p2 - 0.65).abs() < 1e-4);
        assert!(!reloaded.is_complete("track-2"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_eviction_keeps_recently_used_entries_within_capacity() {
        let dir = temp_cache_dir("lru");
        let path = dir.join("loudness-cache.json");

        let mut cache = LoudnessCache::open_with_capacity(path.clone(), 3);
        cache.record("a", -14.0, 0.9);
        cache.record("b", -15.0, 0.8);
        cache.record("c", -16.0, 0.7);
        // Touch "a" so "b" becomes the least-recently used entry.
        assert!(cache.get("a").is_some());
        cache.record("d", -17.0, 0.6);

        assert_eq!(cache.len(), 3);
        assert!(cache.contains("a"), "recently touched 'a' should remain");
        assert!(!cache.contains("b"), "oldest unused 'b' should be evicted");
        assert!(cache.contains("c"));
        assert!(cache.contains("d"));

        cache.save().unwrap();
        let reloaded = LoudnessCache::open_with_capacity(path.clone(), 3);
        assert_eq!(reloaded.len(), 3);
        assert!(!reloaded.contains("b"));
        assert!(reloaded.contains("a"));
        assert!(reloaded.contains("c"));
        assert!(reloaded.contains("d"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_unversioned_cache_is_ignored_and_rebuilt() {
        let dir = temp_cache_dir("v1-ignore");
        let path = dir.join("loudness-cache.json");
        std::fs::create_dir_all(&dir).unwrap();
        // Legacy v0/v1 format with poisoned entry and no `version`.
        let legacy = r#"{"entries":{"poison":{"integrated_lufs":-32.0,"peak":0.1,"last_used":1}}}"#;
        std::fs::write(&path, legacy).unwrap();

        let mut cache = LoudnessCache::open(path.clone());
        assert!(cache.is_empty(), "legacy cache entries must be ignored");

        assert!(cache.record_with_coverage("clean", -14.0, 0.95, 0.96));
        cache.save().unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("\"version\":5"),
            "saved cache must include version: 5: {raw}"
        );

        let mut reloaded = LoudnessCache::open(path);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded.get("clean"), Some((-14.0, 0.95)));
        assert!((reloaded.coverage("clean").unwrap() - 0.96).abs() < 1e-4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn higher_coverage_entry_is_never_downgraded_by_lower_coverage_snippet() {
        let mut cache = LoudnessCache::in_memory();
        assert!(cache.record_with_coverage("t1", -14.0, 0.9, 0.98));
        // Lower-coverage snippet must be rejected.
        assert!(!cache.record_with_coverage("t1", -28.0, 0.2, 0.90));
        assert_eq!(cache.get("t1"), Some((-14.0, 0.9)));
        // Full 1.00 coverage can refine 0.98.
        assert!(cache.record_with_coverage("t1", -14.3, 0.92, 1.0));
        assert_eq!(cache.get("t1"), Some((-14.3, 0.92)));
        // Ordinary entries never acquire completion provenance from coverage alone.
        assert!(!cache.is_complete("t1"));
    }

    #[test]
    fn complete_provenance_supersedes_incomplete_and_is_never_downgraded() {
        let mut cache = LoudnessCache::in_memory();
        // Incomplete entry with full-looking coverage (e.g. legacy or unknown duration).
        assert!(cache.record_with_coverage("t1", -14.0, 0.9, 1.0));
        assert!(!cache.is_complete("t1"));
        // A proven complete measurement supersedes it even with lower coverage.
        assert!(cache.record_with_provenance("t1", -13.5, 0.92, 0.99, true));
        assert!(cache.is_complete("t1"));
        assert_eq!(cache.get("t1"), Some((-13.5, 0.92)));
        assert!((cache.coverage("t1").unwrap() - 0.99).abs() < 1e-4);
        // Incomplete entries cannot replace a complete one, even with higher coverage.
        assert!(!cache.record_with_coverage("t1", -28.0, 0.2, 1.0));
        assert!(!cache.record_with_provenance("t1", -28.0, 0.2, 1.0, false));
        assert_eq!(cache.get("t1"), Some((-13.5, 0.92)));
        assert!(cache.is_complete("t1"));
        // A later complete measurement with higher coverage can still refine it.
        assert!(cache.record_with_provenance("t1", -13.2, 0.93, 1.0, true));
        assert_eq!(cache.get("t1"), Some((-13.2, 0.93)));
        assert!(cache.is_complete("t1"));
    }

    #[test]
    fn failed_save_remains_dirty_and_retries_cleanly() {
        let dir = temp_cache_dir("retry");
        // Create a directory at the target file path so rename() fails with EISDIR/EEXIST.
        let path = dir.join("loudness-cache.json");
        std::fs::create_dir_all(&path).unwrap();

        let cache = Arc::new(Mutex::new(LoudnessCache::open(path.clone())));
        let saver = CacheSaver::default();
        assert!(cache.lock().unwrap().record("track-retry", -15.5, 0.85));
        assert!(cache.lock().unwrap().is_dirty());

        // First save fails, but MUST keep cache dirty for retry!
        assert!(saver.save_sync(&cache).is_err());
        assert!(cache.lock().unwrap().is_dirty());

        // Remove obstructing directory; retry succeeds and persists cleanly.
        std::fs::remove_dir(&path).unwrap();
        saver.save_sync(&cache).expect("retry save succeeds");
        assert!(!cache.lock().unwrap().is_dirty());

        let mut reloaded = LoudnessCache::open(path);
        assert_eq!(reloaded.get("track-retry"), Some((-15.5, 0.85)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atmos_keys_separate_render_layouts_and_keep_other_keys() {
        assert_eq!(key("1", Mix::Stereo, ChannelLayout::Stereo), "1");
        assert_eq!(
            key("1", Mix::DolbyAudio, ChannelLayout::Surround51),
            "1:dolby-audio"
        );
        assert_eq!(
            key("1", Mix::DolbyAudioInStereo, ChannelLayout::Stereo),
            "1:dolby-audio-stereo"
        );
        let layouts = [
            ChannelLayout::Stereo,
            ChannelLayout::Binaural,
            ChannelLayout::Surround51,
            ChannelLayout::Surround71,
        ];
        let keys: Vec<_> = layouts.iter().map(|&l| key("1", Mix::Atmos, l)).collect();
        assert_eq!(keys.len(), 4);
        for (i, a) in keys.iter().enumerate() {
            assert!(a.starts_with("1:atmos:"), "{a}");
            assert_ne!(a, "1:atmos");
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn v3_cache_keeps_other_mixes_and_drops_ambiguous_atmos_entries() {
        let dir = temp_cache_dir("v3-migrate");
        let path = dir.join("loudness-cache.json");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = r#"{
            "version": 3,
            "entries": {
                "1": {"integrated_lufs": -14.0, "peak": 0.9, "coverage": 0.98, "last_used": 1},
                "1:atmos": {"integrated_lufs": -11.0, "peak": 0.8, "coverage": 0.95, "last_used": 2},
                "1:dolby-audio": {"integrated_lufs": -18.0, "peak": 0.7, "coverage": 0.94, "last_used": 3},
                "1:dolby-audio-stereo": {"integrated_lufs": -21.0, "peak": 0.6, "coverage": 0.93, "last_used": 4}
            }
        }"#;
        std::fs::write(&path, legacy).unwrap();

        let mut cache = LoudnessCache::open(path.clone());
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get("1"), Some((-14.0, 0.9)));
        assert_eq!(cache.get("1:dolby-audio"), Some((-18.0, 0.7)));
        assert_eq!(cache.get("1:dolby-audio-stereo"), Some((-21.0, 0.6)));
        assert!(!cache.contains("1:atmos"));
        assert_eq!(cache.get("1:atmos"), None);

        assert!(cache.record(key("1", Mix::Atmos, ChannelLayout::Surround51), -16.0, 0.85));
        cache.save().unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\":5"), "{raw}");
        assert!(!raw.contains("\"1:atmos\""), "{raw}");
        assert!(raw.contains("1:atmos:5.1"), "{raw}");
        assert!(!cache.is_complete("1"));
        assert!(!cache.is_complete(&key("1", Mix::Atmos, ChannelLayout::Surround51)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v4_cache_loads_entries_without_trusting_completion_and_persists_v5() {
        let dir = temp_cache_dir("v4-migrate");
        let path = dir.join("loudness-cache.json");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = r#"{
            "version": 4,
            "entries": {
                "1": {"integrated_lufs": -14.0, "peak": 0.9, "coverage": 0.98, "complete": true, "last_used": 1},
                "1:atmos:5.1": {"integrated_lufs": -20.0, "peak": 0.4, "coverage": 1.0, "complete": true, "last_used": 2}
            }
        }"#;
        std::fs::write(&path, legacy).unwrap();

        let mut cache = LoudnessCache::open(path.clone());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("1"), Some((-14.0, 0.9)));
        assert_eq!(cache.get("1:atmos:5.1"), Some((-20.0, 0.4)));
        assert!(!cache.is_complete("1"));
        assert!(!cache.is_complete("1:atmos:5.1"));
        assert!(
            cache.is_dirty(),
            "v4 migration must persist completion provenance"
        );

        cache.save().expect("save migrated cache");
        assert!(!cache.is_dirty());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\":5"), "{raw}");
        assert!(raw.contains("\"complete\":false"), "{raw}");
        assert!(!raw.contains("\"complete\":true"), "{raw}");

        let mut reloaded = LoudnessCache::open(path);
        assert!(
            !reloaded.is_dirty(),
            "clean v5 reload must not require a save"
        );
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("1"), Some((-14.0, 0.9)));
        assert!(!reloaded.is_complete("1"));
        assert!(!reloaded.is_complete("1:atmos:5.1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_v3_cache(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = r#"{
            "version": 3,
            "entries": {
                "1": {"integrated_lufs": -14.0, "peak": 0.9, "coverage": 0.98, "last_used": 1},
                "1:atmos": {"integrated_lufs": -11.0, "peak": 0.8, "coverage": 0.95, "last_used": 2},
                "1:dolby-audio": {"integrated_lufs": -18.0, "peak": 0.7, "coverage": 0.94, "last_used": 3}
            }
        }"#;
        std::fs::write(path, legacy).unwrap();
    }

    #[test]
    fn v3_migration_persists_via_save_without_new_measurements_and_reloads_clean() {
        let dir = temp_cache_dir("v3-migrate-save");
        let path = dir.join("loudness-cache.json");
        write_v3_cache(&path);

        let mut cache = LoudnessCache::open(path.clone());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("1"), Some((-14.0, 0.9)));
        assert_eq!(cache.get("1:dolby-audio"), Some((-18.0, 0.7)));
        assert!(!cache.contains("1:atmos"));
        assert!(
            cache.is_dirty(),
            "migration must persist without new writes"
        );

        cache.save().expect("save migrated cache");
        assert!(!cache.is_dirty());

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\":5"), "{raw}");
        assert!(!raw.contains("\"1:atmos\""), "{raw}");
        assert!(raw.contains("\"1:dolby-audio\""), "{raw}");

        let mut reloaded = LoudnessCache::open(path);
        assert!(
            !reloaded.is_dirty(),
            "clean v5 reload must not require a save"
        );
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("1"), Some((-14.0, 0.9)));
        assert!(!reloaded.is_complete("1"));
        assert!(!reloaded.contains("1:atmos"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_migration_persists_via_saver_without_new_measurements_and_reloads_clean() {
        let dir = temp_cache_dir("v3-migrate-saver");
        let path = dir.join("loudness-cache.json");
        write_v3_cache(&path);

        let cache = Arc::new(Mutex::new(LoudnessCache::open(path.clone())));
        let saver = CacheSaver::default();
        {
            let guard = cache.lock().unwrap();
            assert_eq!(guard.len(), 2);
            assert!(
                guard.is_dirty(),
                "migration must persist without new writes"
            );
            assert!(guard.snapshot_for_save().is_some());
        }

        saver.save_sync(&cache).expect("save migrated cache");
        assert!(!cache.lock().unwrap().is_dirty());

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\":5"), "{raw}");
        assert!(!raw.contains("\"1:atmos\""), "{raw}");
        assert!(raw.contains("\"1:dolby-audio\""), "{raw}");

        let mut reloaded = LoudnessCache::open(path);
        assert!(
            !reloaded.is_dirty(),
            "clean v5 reload must not require a save"
        );
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("1:dolby-audio"), Some((-18.0, 0.7)));
        assert!(!reloaded.is_complete("1:dolby-audio"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_recovers_to_empty_cache() {
        let dir = temp_cache_dir("corrupt");
        let path = dir.join("loudness-cache.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, b"{ not valid json").unwrap();

        let cache = LoudnessCache::open(path);
        assert!(cache.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
