//! Only visible large covers request a loop. The still image stays underneath throughout.
#[cfg(feature = "real")]
mod hls;

#[cfg(all(target_os = "linux", feature = "real"))]
mod codecs;
#[cfg(all(target_os = "linux", feature = "real"))]
pub(crate) use codecs::{CodecSetup, check_linux_video, init_linux_video};

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rune::{NativeSurfaceId, Player, PlayerState, Tx};

use crate::app::Lyra;
use crate::backend::Backend;

static DECODER: OnceLock<bool> = OnceLock::new();

// A silent, two-frame 64x64 H.264 clip. Use the same native file path as real loops:
// GStreamer can reject a fragmented MP4 when fed through a memory stream.
#[cfg(feature = "real")]
pub(crate) fn decoder_available() -> Option<bool> {
    if let Some(&available) = DECODER.get() {
        return Some(available);
    }
    let dir = tempfile::tempdir().ok()?;
    let path = dir.path().join("probe.mp4");
    std::fs::write(&path, include_bytes!("probe.mp4")).ok()?;
    Some(*DECODER.get_or_init(|| {
        let player = Player::video_only(path);
        // Media Foundation can take many seconds to load on a slow PC.
        for _ in 0..if cfg!(windows) { 600 } else { 100 } {
            player.preload();
            // On Windows only a control call takes in what the decoder has to say.
            #[cfg(windows)]
            player.pause();
            match player.state() {
                PlayerState::Failed(error) => {
                    log::debug!("animated cover decoder: {error}");
                    return false;
                }
                PlayerState::Loading => (),
                _ if player.natural_size().is_some() => return true,
                _ => (),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }))
}

enum State {
    Loading(Arc<()>),
    Absent,
    Failed(Instant),
    Ready(Film),
}

// A departing page and its destination can both show the same loop.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum CoverView {
    Hero(crate::app::Page),
    NowPlaying,
}

struct Film {
    player: Player,
    visible: Vec<CoverView>,
}

impl Film {
    fn new(player: Player) -> Self {
        player.set_looping(true);
        Self {
            player,
            visible: Vec::new(),
        }
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        // An exiting element can still draw the player's last frame.
        if !self.visible.is_empty() {
            self.player.pause();
        }
    }
}

#[derive(Default)]
pub struct Films(Vec<(String, State)>);

impl Films {
    pub fn reset(&mut self) {
        self.0.clear();
    }

    pub fn decoder_missing(&self) -> bool {
        DECODER.get() == Some(&false)
    }

    pub fn get(&self, key: &str) -> Option<Option<&Player>> {
        let (_, state) = self.0.iter().find(|(k, _)| k == key)?;
        Some(match state {
            State::Ready(film) => Some(&film.player),
            _ => None,
        })
    }

    #[cfg(all(
        test,
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    pub(crate) fn insert_ready(&mut self, key: &str) -> Player {
        let player = Player::video_only(PathBuf::from("synthetic-cover.mp4"));
        self.0
            .push((key.into(), State::Ready(Film::new(player.clone()))));
        player
    }

    pub fn set_visible(
        &mut self,
        id: NativeSurfaceId,
        view: &CoverView,
        visible: bool,
        focused: bool,
    ) {
        let Some(film) = self.0.iter_mut().find_map(|(_, state)| match state {
            State::Ready(film) if film.player.surface().id() == id => Some(film),
            _ => None,
        }) else {
            return;
        };
        // A clipped view can subsequently unmount. Remove it only once.
        if visible {
            if !film.visible.contains(view) {
                film.visible.push(view.clone());
                if focused && film.visible.len() == 1 {
                    film.player.play();
                }
            }
        } else if let Some(i) = film.visible.iter().position(|v| v == view) {
            film.visible.swap_remove(i);
            if film.visible.is_empty() {
                film.player.pause();
            }
        }
    }

    pub fn focus(&self, focused: bool) {
        for (_, state) in &self.0 {
            if let State::Ready(film) = state
                && !film.visible.is_empty()
            {
                if focused {
                    film.player.play();
                } else {
                    film.player.pause();
                }
            }
        }
    }

    fn make_room(&mut self) {
        if self.0.len() == 4 {
            let index = self
                .0
                .iter()
                .position(
                    |(_, state)| !matches!(state, State::Ready(film) if !film.visible.is_empty()),
                )
                .unwrap_or(0);
            self.0.remove(index);
        }
    }

    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        let now = Instant::now();
        let before = self.0.len();
        let mut failed = false;
        self.0.retain_mut(|(_, state)| {
            if let State::Ready(film) = state
                && matches!(film.player.state(), PlayerState::Failed(_))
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
        self.films.make_room();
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
                let Some(token) = completion.upgrade() else {
                    return false;
                };
                let Some((_, state)) = s.films.0.iter_mut().find(
                    |(_, state)| matches!(state, State::Loading(slot) if Arc::ptr_eq(slot, &token)),
                ) else {
                    return false;
                };
                *state = match result {
                    // The request may finish after navigation. Only a visible
                    // cover should start decoding, including on focus regain.
                    Ok(Some(path)) => State::Ready(Film::new(Player::video_only(path))),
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

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn eviction_preserves_visible_covers_when_an_inactive_slot_is_available() {
        let mut films = Films::default();
        let cover = films.insert_ready("mounted");
        films.set_visible(cover.surface().id(), &CoverView::NowPlaying, true, true);
        let token = Arc::new(());
        let job = Arc::downgrade(&token);
        films.0.push(("pending".into(), State::Loading(token)));
        films.insert_ready("cached");
        films.0.push(("missing".into(), State::Absent));

        films.make_room();

        assert!(cover.is_playing());
        assert!(films.get("mounted").is_some());
        assert!(films.get("pending").is_none());
        assert!(job.upgrade().is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn evicting_a_visible_cover_pauses_the_retained_player() {
        let mut films = Films::default();
        let players = ["first", "second", "third", "fourth"].map(|key| {
            let player = films.insert_ready(key);
            films.set_visible(player.surface().id(), &CoverView::NowPlaying, true, true);
            assert!(player.is_playing());
            player
        });

        films.make_room();

        assert!(films.get("first").is_none());
        assert!(!players[0].is_playing());
        assert!(players[1..].iter().all(Player::is_playing));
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
