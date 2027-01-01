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

use rune::{Player, PlayerState, Tx};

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

enum Decoder {
    Player(Player),
    #[cfg(test)]
    Fake(Arc<FakeDecoder>),
}

impl Decoder {
    fn play(&self) {
        match self {
            Decoder::Player(player) => player.play(),
            #[cfg(test)]
            Decoder::Fake(player) => player.set(true),
        }
    }

    fn pause(&self) {
        match self {
            Decoder::Player(player) => player.pause(),
            #[cfg(test)]
            Decoder::Fake(player) => player.set(false),
        }
    }

    fn failed(&self) -> bool {
        match self {
            Decoder::Player(player) => matches!(player.state(), PlayerState::Failed(_)),
            #[cfg(test)]
            Decoder::Fake(_) => false,
        }
    }

    fn player(&self) -> Option<&Player> {
        match self {
            Decoder::Player(player) => Some(player),
            #[cfg(test)]
            Decoder::Fake(_) => None,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct FakeDecoder {
    calls: std::sync::Mutex<Vec<&'static str>>,
    playing: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl FakeDecoder {
    fn set(&self, playing: bool) {
        self.calls
            .lock()
            .unwrap()
            .push(if playing { "play" } else { "pause" });
        self.playing
            .store(playing, std::sync::atomic::Ordering::SeqCst);
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    fn playing(&self) -> bool {
        self.playing.load(std::sync::atomic::Ordering::SeqCst)
    }
}

enum State {
    Loading(Arc<()>),
    Absent,
    Failed(Instant),
    Ready(Decoder),
}

pub struct Films {
    entries: Vec<(String, State)>,
    /// Last motion gate applied to ready decoders (window visible+focused, reduce motion off).
    active: bool,
}

impl Default for Films {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            active: true,
        }
    }
}

impl Films {
    pub fn reset(&mut self) {
        self.entries.clear();
    }

    pub fn decoder_missing(&self) -> bool {
        DECODER.get() == Some(&false)
    }

    pub fn get(&self, key: &str) -> Option<Option<&Player>> {
        let (_, state) = self.entries.iter().find(|(k, _)| k == key)?;
        Some(match state {
            State::Ready(decoder) => decoder.player(),
            _ => None,
        })
    }

    /// Pauses or resumes every ready decoder when the visibility/focus/reduced-motion
    /// gate changes. Repeated notifications at the same gate do nothing.
    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        self.active = active;
        for (_, state) in &self.entries {
            if let State::Ready(decoder) = state {
                if active {
                    decoder.play();
                } else {
                    decoder.pause();
                }
            }
        }
    }

    /// Reports failed decoders and re-arms failed-download retry timers. While the window
    /// is hidden, both render-only retry work and its wakeups stay asleep until shown.
    pub fn tick(&mut self, tx: &mut Tx, rendering: bool) -> bool {
        if !rendering {
            return false;
        }
        let now = Instant::now();
        let before = self.entries.len();
        let mut failed = false;
        self.entries.retain_mut(|(_, state)| {
            if let State::Ready(decoder) = state
                && decoder.failed()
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
        failed || self.entries.len() != before
    }
}

impl Lyra {
    pub fn can_animate(&self, song: &str) -> bool {
        matches!(self.animated_artwork_px, 486 | 768 | 1080)
            && self.media_cache_gib != 0
            && self.window_visible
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
        if self.films.entries.len() == 4 {
            self.films.entries.remove(0);
        }
        // Dropping the slot cancels subsequent requests and invalidates late completions,
        // even when the same cover is immediately requested again.
        let token = Arc::new(());
        let job = Arc::downgrade(&token);
        let completion = job.clone();
        self.films
            .entries
            .push((key.clone(), State::Loading(token)));
        let side = self.animated_artwork_px;
        let offline = self.offline_mode;
        self.spawn(
            "animated cover",
            move |be| load(be, &key, &song, side, offline, || job.strong_count() != 0),
            move |s, result| {
                let Some(token) = completion.upgrade() else {
                    return false;
                };
                let motion = s.motion_allowed();
                let Some((_, state)) = s.films.entries.iter_mut().find(
                    |(_, state)| matches!(state, State::Loading(slot) if Arc::ptr_eq(slot, &token)),
                ) else {
                    return false;
                };
                *state = match result {
                    Ok(Some(path)) => {
                        let player = Player::video_only(path);
                        player.set_looping(true);
                        // A decoder that finishes loading while hidden or unfocused stays
                        // paused; the visibility/focus gate resumes it when seen again.
                        if motion {
                            player.play();
                        }
                        State::Ready(Decoder::Player(player))
                    }
                    Ok(None) => State::Absent,
                    Err(()) => State::Failed(Instant::now() + Duration::from_secs(60)),
                };
                s.films.active = motion;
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
        let mut films = Films {
            entries: vec![
                ("loading".into(), State::Loading(token)),
                ("missing".into(), State::Absent),
                ("retry".into(), State::Failed(Instant::now())),
                (
                    "later".into(),
                    State::Failed(Instant::now() + Duration::from_secs(60)),
                ),
            ],
            active: true,
        };
        let mut tx = Tx::default();
        assert!(!films.tick(&mut tx, false));
        assert!(films.get("retry").is_some(), "hidden keeps retry asleep");
        assert!(films.tick(&mut tx, true));
        assert!(films.get("retry").is_none());
        for key in ["loading", "missing", "later"] {
            assert!(matches!(films.get(key), Some(None)));
        }
        assert!(!films.tick(&mut tx, true));
        films.reset();
        assert!(job.upgrade().is_none());
        assert!(films.get("missing").is_none());
    }

    #[test]
    fn decoders_pause_for_hidden_or_unfocused_windows_and_resume_when_seen() {
        let fake = Arc::new(FakeDecoder::default());
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.films
            .entries
            .push(("cover".into(), State::Ready(Decoder::Fake(fake.clone()))));
        let mut tx = Tx::default();
        let active = app.motion_allowed();
        app.films.set_active(active);

        // Hidden (minimized/occluded) pauses even a focused window.
        app.set_window_visible(false, &mut tx);
        assert_eq!(fake.calls(), ["pause"]);
        assert!(!fake.playing());

        // Focus notifications while hidden must not resume the decoder.
        app.set_window_focused(false, &mut tx);
        app.set_window_focused(true, &mut tx);
        assert_eq!(fake.calls(), ["pause"]);

        // Showing resumes only when focus is present.
        app.set_window_visible(true, &mut tx);
        assert_eq!(fake.calls(), ["pause", "play"]);
        assert!(fake.playing());
        app.set_window_focused(false, &mut tx);
        assert_eq!(fake.calls(), ["pause", "play", "pause"]);
        app.set_window_visible(false, &mut tx);
        app.set_window_visible(true, &mut tx);
        assert_eq!(
            fake.calls(),
            ["pause", "play", "pause"],
            "still unfocused after showing"
        );
        app.set_window_focused(true, &mut tx);
        assert_eq!(fake.calls(), ["pause", "play", "pause", "play"]);

        // Reduce motion blocks the shared motion gate even when visible and focused.
        app.be.mock = false;
        app.animated_artwork_px = 486;
        assert!(app.can_animate("123"));
        app.reduce_motion = true;
        assert!(!app.motion_allowed());
        assert!(!app.can_animate("123"));
        app.reduce_motion = false;
        assert!(app.motion_allowed());
        assert!(app.can_animate("123"));
    }

    #[test]
    fn hidden_window_requests_no_animated_cover_decoder() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.be.mock = false;
        app.animated_artwork_px = 486;
        app.media_cache_gib = 1;
        assert!(app.can_animate("123"));
        app.set_window_visible(false, &mut Tx::default());
        assert!(!app.can_animate("123"));
        app.want_film("cover".into(), "123".into());
        assert!(
            app.films.get("cover").is_none(),
            "hidden window must not load an animated-cover decoder"
        );
        app.set_window_visible(true, &mut Tx::default());
        assert!(app.can_animate("123"));
    }

    #[test]
    fn visibility_gate_keeps_reduced_motion_still() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.reduce_motion = true;
        app.window_visible = true;
        app.window_focused = true;
        assert!(app.render_active());
        assert!(!app.motion_allowed());
        app.reduce_motion = false;
        app.window_visible = false;
        assert!(!app.render_active());
        assert!(!app.motion_allowed());
        app.window_visible = true;
        app.window_focused = false;
        assert!(
            app.render_active(),
            "unfocused visible windows still render"
        );
        assert!(!app.motion_allowed(), "but continuous motion pauses");
        app.window_focused = true;
        assert!(app.motion_allowed());
    }

    #[test]
    fn failed_retry_timer_sleeps_while_hidden() {
        use rune::{Env, Runtime, el};

        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.films.entries.push((
            "later".into(),
            State::Failed(Instant::now() + Duration::from_secs(60)),
        ));
        app.set_window_visible(false, &mut Tx::default());
        let mut rt = Runtime::new(app, |_, _| el(), (400.0, 300.0), Env::default());
        rt.poll = Some(|s, _, tx| s.films.tick(tx, s.render_active()));
        rt.frame(0.0);
        assert_eq!(rt.next_wake(), None, "hidden retry timer must not wake");
        rt.state.set_window_visible(true, &mut Tx::default());
        rt.frame(0.0);
        assert!(
            rt.next_wake()
                .is_some_and(|wait| wait > Duration::from_secs(50)),
            "visible retry timer is armed again"
        );
    }

    #[test]
    fn offline_misses_are_forgotten_on_reconnect() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.toggle_offline_mode();
        app.films.entries.push(("offline".into(), State::Absent));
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
