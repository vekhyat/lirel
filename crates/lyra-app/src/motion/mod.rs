//! Only visible large covers request a loop. The still image stays underneath throughout.
#[cfg(feature = "real")]
mod hls;

#[cfg(all(target_os = "linux", feature = "real"))]
mod codecs;
#[cfg(all(target_os = "linux", feature = "real"))]
pub(crate) use codecs::{CodecSetup, check_linux_video, init_linux_video};

use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "real")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use rune::{Player, PlayerState, Tx};

use crate::app::Lyra;
use crate::backend::Backend;

const DECODER_UNKNOWN: u8 = 0;
#[cfg(feature = "real")]
const DECODER_AVAILABLE: u8 = 1;
const DECODER_MISSING: u8 = 2;

static DECODER: AtomicU8 = AtomicU8::new(DECODER_UNKNOWN);
#[cfg(feature = "real")]
static DECODER_PROBE: Mutex<()> = Mutex::new(());

#[cfg(all(target_os = "linux", feature = "real"))]
pub(super) fn decoder_is_available() -> bool {
    DECODER.load(Ordering::Acquire) == DECODER_AVAILABLE
}

// A silent, two-frame 64x64 H.264 clip. Use the same native file path as real loops:
// GStreamer can reject a fragmented MP4 when fed through a memory stream.
#[cfg(feature = "real")]
pub(crate) fn decoder_available() -> Option<bool> {
    match DECODER.load(Ordering::Acquire) {
        DECODER_AVAILABLE => return Some(true),
        DECODER_MISSING => return Some(false),
        _ => {}
    }
    let _guard = DECODER_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    match DECODER.load(Ordering::Acquire) {
        DECODER_AVAILABLE => return Some(true),
        DECODER_MISSING => return Some(false),
        _ => {}
    }
    let dir = tempfile::tempdir().ok()?;
    let path = dir.path().join("probe.mp4");
    std::fs::write(&path, include_bytes!("probe.mp4")).ok()?;
    let player = Player::video_only(path);
    // A slow system can take many seconds to load its decoder.
    for _ in 0..600 {
        player.preload();
        // On Windows, `preload` starts the decoder without reconciling its news until a
        // control call runs `apply()`.
        #[cfg(windows)]
        player.pause();
        match player.state() {
            PlayerState::Failed(error) => {
                log::debug!("animated cover decoder: {error}");
                DECODER.store(DECODER_MISSING, Ordering::Release);
                return Some(false);
            }
            PlayerState::Loading => (),
            _ if player.natural_size().is_some() => {
                DECODER.store(DECODER_AVAILABLE, Ordering::Release);
                return Some(true);
            }
            _ => (),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // A slow probe times out without permanently disabling animated artwork; returning `None`
    // lets `load()` schedule a transient retry instead of marking the cover permanently absent.
    None
}

enum State {
    Loading(Arc<()>),
    Absent,
    Failed(Instant),
    Ready(Player),
}

#[derive(Default)]
pub struct Films(Vec<(String, State)>);

impl Films {
    pub fn reset(&mut self) {
        self.0.clear();
    }

    pub fn decoder_missing(&self) -> bool {
        DECODER.load(Ordering::Acquire) == DECODER_MISSING
    }

    pub fn get(&self, key: &str) -> Option<Option<&Player>> {
        let (_, state) = self.0.iter().find(|(k, _)| k == key)?;
        Some(match state {
            State::Ready(player) => Some(player),
            _ => None,
        })
    }

    pub fn focus(&self, focused: bool) {
        for (_, state) in &self.0 {
            if let State::Ready(player) = state {
                if focused {
                    player.play()
                } else {
                    player.pause()
                }
            }
        }
    }

    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        let now = Instant::now();
        let before = self.0.len();
        let mut failed = false;
        self.0.retain_mut(|(_, state)| {
            if let State::Ready(player) = state
                && matches!(player.state(), PlayerState::Failed(_))
            {
                failed = true;
                *state = State::Failed(now + Duration::from_secs(60));
            }
            if let State::Failed(at) = state {
                if *at <= now {
                    return false;
                }
                tx.wake_after(*at - now);
            }
            true
        });
        failed || self.0.len() != before
    }
}

impl Lyra {
    pub fn can_animate(&self, song: &str) -> bool {
        matches!(self.animated_artwork_px, 486 | 768 | 1080)
            && self.media_cache_gib != 0
            && !self.reduce_motion
            && !self.be.mock
            && !self.films.decoder_missing()
            && !song.is_empty()
            && !lyra_core::is_library_song_id(song)
    }

    pub fn want_film(&mut self, key: String, song: String) {
        if !self.can_animate(&song) || self.films.get(&key).is_some() {
            return;
        }
        if self.films.0.len() == 4 {
            self.films.0.remove(0);
        }
        // Dropping the slot cancels subsequent requests and invalidates late completions,
        // even when the same cover is immediately requested again.
        let token = Arc::new(());
        let job = Arc::downgrade(&token);
        let completion = job.clone();
        self.films.0.push((key.clone(), State::Loading(token)));
        let side = self.animated_artwork_px;
        let offline = self.offline_mode;
        self.spawn(
            "animated cover",
            move |be| load(be, &key, &song, side, offline, || job.strong_count() != 0),
            move |s, result| {
                // Also when the cover itself is no longer wanted.
                #[cfg(all(target_os = "linux", feature = "real"))]
                if s.films.decoder_missing()
                    && matches!(s.cover_codec_setup, crate::motion::CodecSetup::Idle)
                {
                    s.ensure_cover_codecs();
                }
                let Some(token) = completion.upgrade() else {
                    return false;
                };
                let Some((_, state)) = s.films.0.iter_mut().find(
                    |(_, state)| matches!(state, State::Loading(slot) if Arc::ptr_eq(slot, &token)),
                ) else {
                    return false;
                };
                *state = match result {
                    Ok(Some(path)) => {
                        let player = Player::video_only(path);
                        player.set_looping(true);
                        if s.window_focused {
                            player.play();
                        }
                        State::Ready(player)
                    }
                    Ok(None) => State::Absent,
                    Err(()) => State::Failed(Instant::now() + Duration::from_secs(60)),
                };
                true
            },
        );
    }
}

/// A successful miss (no editorial video or an offline miss) lasts until the slot
/// is reset. Transport and storage failures get another chance while still visible.
#[cfg(feature = "real")]
fn load(
    be: &Backend,
    key: &str,
    song: &str,
    side: u32,
    offline: bool,
    active: impl Fn() -> bool,
) -> Result<Option<PathBuf>, ()> {
    let cache = lyra_player::media_cache::Cover::new(key, side).ok_or(())?;
    if !active() {
        return Ok(None);
    }
    let cached = cache.read(hls::MAX_FILM);
    if (cached.is_none() && offline) || !decoder_available().ok_or(())? || !active() {
        return Ok(None);
    }
    if cached.is_some() {
        return Ok(cached);
    }
    let Some(master) = be.catalog.motion_cover(song).map_err(|_| ())? else {
        return Ok(None);
    };
    let Some(bytes) = hls::download(&master, side, &active)? else {
        return Ok(None);
    };
    if !active() {
        return Ok(None);
    }
    cache.store(&bytes).map_err(|_| ())
}

#[cfg(not(feature = "real"))]
fn load(
    _: &Backend,
    _: &str,
    _: &str,
    _: u32,
    _: bool,
    _: impl Fn() -> bool,
) -> Result<Option<PathBuf>, ()> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failed_requests_expire_and_reset_cancels_inflight_work() {
        let token = Arc::new(());
        let job = Arc::downgrade(&token);
        let mut films = Films(vec![
            ("loading".into(), State::Loading(token)),
            ("missing".into(), State::Absent),
            ("retry".into(), State::Failed(Instant::now())),
            (
                "later".into(),
                State::Failed(Instant::now() + Duration::from_secs(60)),
            ),
        ]);
        assert!(films.tick(&mut Tx::default()));
        assert!(films.get("retry").is_none());
        for key in ["loading", "missing", "later"] {
            assert!(matches!(films.get(key), Some(None)));
        }
        assert!(!films.tick(&mut Tx::default()));
        films.reset();
        assert!(job.upgrade().is_none());
        assert!(films.get("missing").is_none());
    }

    #[test]
    fn offline_misses_are_forgotten_on_reconnect() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.toggle_offline_mode();
        app.films.0.push(("offline".into(), State::Absent));
        app.toggle_offline_mode();
        assert!(app.films.get("offline").is_none());
    }

    #[test]
    fn policy_blocks_requests_before_the_probe() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.be.mock = false;
        assert!(!app.can_animate("123"));
        app.animated_artwork_px = 486;
        assert!(app.can_animate("123"));
        assert!(!app.can_animate("i.local"));
        app.reduce_motion = true;
        assert!(!app.can_animate("123"));
        app.reduce_motion = false;
        app.media_cache_gib = 0;
        assert!(!app.can_animate("123"));
    }
}
