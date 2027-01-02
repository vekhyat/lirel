//! Offline scrobble queue. Persisted so a crash or a network failure does not lose plays.
//!
//! Deduped on artist + track + start timestamp (what Last.fm itself rejects as a duplicate).
//! The file never contains the session key, API secret, or request signature.

use std::collections::HashSet;
use std::path::PathBuf;

use lyra_core::files::StateFile;
use serde::{Deserialize, Serialize};

/// Last.fm accepts at most 50 scrobbles per `track.scrobble` call.
pub(crate) const BATCH: usize = 50;

/// Last.fm ignores scrobbles older than two weeks. Nothing else limits the queue.
pub(crate) const MAX_AGE_SECS: u64 = 14 * 24 * 60 * 60;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct QueuedScrobble {
    pub artist: String,
    pub track: String,
    pub album: String,
    pub timestamp: u64,
    #[serde(default)]
    pub duration_secs: u32,
    #[serde(default)]
    pub track_number: Option<u32>,
    /// artist, title, and the unix time the play started. Not a secret.
    #[serde(default)]
    pub key: String,
}

impl QueuedScrobble {
    pub(crate) fn new(
        artist: String,
        track: String,
        album: String,
        timestamp: u64,
        duration_secs: u32,
        track_number: Option<u32>,
    ) -> Self {
        let key = dedupe_key(&artist, &track, timestamp);
        Self {
            artist,
            track,
            album,
            timestamp,
            duration_secs,
            track_number,
            key,
        }
    }

    pub(crate) fn ensure_key(&mut self) {
        if self.key.is_empty() {
            self.key = dedupe_key(&self.artist, &self.track, self.timestamp);
        }
    }
}

pub(crate) fn dedupe_key(artist: &str, track: &str, timestamp: u64) -> String {
    format!("{artist}\u{1}{track}\u{1}{timestamp}")
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub(crate) struct QueueFile {
    pub scrobbles: Vec<QueuedScrobble>,
    /// Unix seconds. [`crate::Scrobbler::flush`] is a no-op until then after a failure.
    #[serde(default)]
    pub next_attempt_unix: u64,
    #[serde(default)]
    pub attempt: u32,
}

/// First failure waits 5 s (60 s if rate-limited), then doubles, capped.
pub(crate) fn backoff_secs(attempt: u32, rate_limited: bool) -> u64 {
    let base: u64 = if rate_limited { 60 } else { 5 };
    let shift = attempt.min(8);
    let wait = base.saturating_mul(1_u64 << shift);
    let cap = if rate_limited { 30 * 60 } else { 10 * 60 };
    wait.min(cap)
}

pub(crate) fn push(queue: &mut QueueFile, item: QueuedScrobble) -> bool {
    if item.artist.is_empty() || item.track.is_empty() || item.timestamp == 0 {
        return false;
    }
    if queue
        .scrobbles
        .iter()
        .any(|existing| existing.key == item.key)
    {
        return false;
    }
    queue.scrobbles.push(item);
    true
}

/// Drop scrobbles Last.fm would ignore. Returns whether anything was removed.
pub(crate) fn drop_expired(queue: &mut QueueFile, now: u64) -> bool {
    let before = queue.scrobbles.len();
    queue
        .scrobbles
        .retain(|item| now.saturating_sub(item.timestamp) <= MAX_AGE_SECS);
    queue.scrobbles.len() != before
}

/// The plays waiting in `path`, and the file to save them to.
pub(crate) fn load(path: PathBuf) -> (QueueFile, StateFile) {
    let (queue, file) = StateFile::open::<QueueFile>(path);
    let mut queue = queue.unwrap_or_default();
    for item in &mut queue.scrobbles {
        item.ensure_key();
    }
    queue
        .scrobbles
        .retain(|item| !item.artist.is_empty() && !item.track.is_empty());
    dedupe_in_place(&mut queue);
    (queue, file)
}

fn dedupe_in_place(queue: &mut QueueFile) {
    let mut seen = HashSet::with_capacity(queue.scrobbles.len());
    let keep: Vec<bool> = queue
        .scrobbles
        .iter()
        .map(|item| seen.insert(item.key.as_str()))
        .collect();
    let mut idx = 0;
    queue.scrobbles.retain(|_| {
        let kept = keep[idx];
        idx += 1;
        kept
    });
}

pub(crate) fn save(file: &StateFile, queue: &QueueFile) -> std::io::Result<()> {
    if queue.scrobbles.is_empty() && queue.attempt == 0 && queue.next_attempt_unix == 0 {
        file.remove()
    } else {
        file.save(queue)
    }
}

#[cfg(test)]
mod tests {
    use super::{QueueFile, QueuedScrobble, push};

    fn item(timestamp: u64) -> QueuedScrobble {
        QueuedScrobble::new(
            "Artist".into(),
            "Title".into(),
            "Album".into(),
            timestamp,
            180,
            Some(1),
        )
    }

    #[test]
    fn push_dedupes_on_artist_track_and_timestamp() {
        let mut queue = QueueFile::default();
        assert!(push(&mut queue, item(1_700_000_000)));
        assert!(!push(&mut queue, item(1_700_000_000)));
        assert!(push(&mut queue, item(1_700_000_100)));
        assert_eq!(queue.scrobbles.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn save_and_load_enforce_0700_dir_and_0600_file_permissions() {
        use super::{load, save};
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("lyra-scrobble-perms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("state");
        let path = dir.join("scrobble-queue.json");

        let mut queue = QueueFile::default();
        assert!(push(&mut queue, item(1_700_000_000)));
        save(&load(path.clone()).1, &queue).unwrap();

        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Ensure no lingering temp files remain after atomic rename.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);

        // Simulate looser existing permissions and verify load + save tighten them.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (reloaded, file) = load(path.clone());
        assert_eq!(reloaded.scrobbles.len(), 1);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        save(&file, &reloaded).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
