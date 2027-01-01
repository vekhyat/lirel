//! Animated covers. Only visible large covers request a loop, and the still image stays
//! underneath throughout. On Linux a built-in OpenH264 decoder turns the loop into paced RGBA
//! frames; Windows keeps using Rune's Media Foundation video surface.
#[cfg(all(target_os = "linux", feature = "real"))]
mod decode;
#[cfg(feature = "real")]
mod hls;

use std::path::PathBuf;
use std::sync::Arc;
#[cfg(not(all(target_os = "linux", feature = "real")))]
use std::sync::OnceLock;
#[cfg(any(all(target_os = "linux", feature = "real"), test))]
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use lyra_core::MotionTarget;
use rune::Tx;

use crate::app::Lyra;
use crate::backend::Backend;

#[cfg(not(all(target_os = "linux", feature = "real")))]
static DECODER: OnceLock<bool> = OnceLock::new();

/// How many loops may exist at once, and how long an offscreen loop is kept before release.
const MAX_FILMS: usize = 4;
const HIDDEN_LINGER: Duration = Duration::from_secs(3);
const RETRY_DELAY: Duration = Duration::from_secs(60);

/// A decoder probe clip. Only Windows and other non-Linux targets need it: Linux always uses
/// the compiled-in decoder.
#[cfg(all(feature = "real", not(all(target_os = "linux", feature = "real"))))]
pub(crate) fn decoder_available() -> Option<bool> {
    if let Some(&available) = DECODER.get() {
        return Some(available);
    }
    let dir = tempfile::tempdir().ok()?;
    let path = dir.path().join("probe.mp4");
    std::fs::write(&path, include_bytes!("probe.mp4")).ok()?;
    Some(*DECODER.get_or_init(|| {
        let player = rune::Player::video_only(path);
        // Media Foundation can take many seconds to load on a slow PC.
        for _ in 0..if cfg!(windows) { 600 } else { 100 } {
            player.preload();
            // On Windows only a control call takes in what the decoder has to say.
            #[cfg(windows)]
            player.pause();
            match player.state() {
                rune::PlayerState::Failed(error) => {
                    log::debug!("animated cover decoder: {error}");
                    return false;
                }
                rune::PlayerState::Loading => (),
                _ if player.natural_size().is_some() => return true,
                _ => (),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }))
}

/// Linux always has its built-in H.264 decoder.
#[cfg(all(target_os = "linux", feature = "real"))]
pub(crate) fn decoder_available() -> Option<bool> {
    Some(true)
}

/// Smoke-check the animated-cover decoder. Linux uses the built-in decoder, without GStreamer
/// or any other system codec.
#[cfg(all(target_os = "linux", feature = "real"))]
pub(crate) fn check_animated_decoder() -> bool {
    decode::check(include_bytes!("probe.mp4"))
}

/// Wakes decoder threads when motion is paused, resumed or stopped, without polling while
/// the window is hidden.
#[cfg(any(all(target_os = "linux", feature = "real"), test))]
pub(super) struct Gate {
    state: Mutex<GateState>,
    wake: Condvar,
}

#[cfg(any(all(target_os = "linux", feature = "real"), test))]
#[derive(Clone, Copy, Default)]
struct GateState {
    active: bool,
    stopped: bool,
}

#[cfg(any(all(target_os = "linux", feature = "real"), test))]
impl Gate {
    fn new(active: bool) -> Self {
        Self {
            state: Mutex::new(GateState {
                active,
                stopped: false,
            }),
            wake: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(all(target_os = "linux", feature = "real"))]
    pub(super) fn is_active(&self) -> bool {
        let state = self.lock();
        state.active && !state.stopped
    }

    #[cfg(all(target_os = "linux", feature = "real"))]
    pub(super) fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    fn set_active(&self, active: bool) {
        let mut state = self.lock();
        if state.active != active {
            state.active = active;
            self.wake.notify_all();
        }
    }

    fn stop(&self) {
        let mut state = self.lock();
        if !state.stopped {
            state.stopped = true;
            self.wake.notify_all();
        }
    }

    /// Blocks while paused; returns false once stopped.
    pub(super) fn wait_active(&self) -> bool {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return false;
            }
            if state.active {
                return true;
            }
            state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until `due` while active. Returns false if stopped or paused first.
    pub(super) fn wait_until(&self, due: Instant) -> bool {
        let mut state = self.lock();
        loop {
            if state.stopped || !state.active {
                return false;
            }
            let now = Instant::now();
            if now >= due {
                return true;
            }
            let (next, _) = self
                .wake
                .wait_timeout(state, due - now)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }
}

#[cfg(all(target_os = "linux", feature = "real"))]
struct BuiltinFilm {
    pixels: rune::Pixels,
    gate: Arc<Gate>,
    failed: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(all(target_os = "linux", feature = "real"))]
impl BuiltinFilm {
    fn start(path: PathBuf, active: bool) -> Self {
        let pixels = rune::Pixels::new();
        let gate = Arc::new(Gate::new(active));
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (thread_pixels, thread_gate, thread_failed) =
            (pixels.clone(), gate.clone(), failed.clone());
        let thread = std::thread::Builder::new()
            .name("animated-cover".into())
            .spawn(move || {
                let video = match std::fs::read(&path) {
                    Ok(video) => video,
                    Err(_) => {
                        thread_failed.store(true, std::sync::atomic::Ordering::Release);
                        return;
                    }
                };
                let result = decode::run(video, thread_gate, move |frame| {
                    thread_pixels.set(frame.width, frame.height, frame.rgba);
                });
                if result.is_err() {
                    thread_failed.store(true, std::sync::atomic::Ordering::Release);
                }
            })
            .ok();
        if thread.is_none() {
            failed.store(true, std::sync::atomic::Ordering::Release);
        }
        Self {
            pixels,
            gate,
            failed,
            thread,
        }
    }

    fn set_active(&self, active: bool) {
        self.gate.set_active(active);
    }

    fn failed(&self) -> bool {
        self.failed.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        self.gate.stop();
        if let Some(thread) = self.thread.take()
            && thread.is_finished()
        {
            let _ = thread.join();
        }
    }
}

#[cfg(all(target_os = "linux", feature = "real"))]
impl Drop for BuiltinFilm {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) enum FilmRef<'a> {
    #[cfg(not(all(target_os = "linux", feature = "real")))]
    Player(&'a rune::Player),
    #[cfg(any(all(target_os = "linux", feature = "real"), test))]
    Pixels(&'a rune::Pixels),
}

enum Decoder {
    #[cfg(all(target_os = "linux", feature = "real"))]
    Builtin(BuiltinFilm),
    #[cfg(not(all(target_os = "linux", feature = "real")))]
    Player(rune::Player),
    #[cfg(test)]
    Fake(Arc<FakeDecoder>),
}

impl Decoder {
    fn open(path: PathBuf, active: bool) -> Self {
        #[cfg(all(target_os = "linux", feature = "real"))]
        {
            Decoder::Builtin(BuiltinFilm::start(path, active))
        }
        #[cfg(not(all(target_os = "linux", feature = "real")))]
        {
            let player = rune::Player::video_only(path);
            player.set_looping(true);
            if active {
                player.play();
            }
            Decoder::Player(player)
        }
    }

    fn set_active(&self, active: bool) {
        match self {
            #[cfg(all(target_os = "linux", feature = "real"))]
            Decoder::Builtin(film) => film.set_active(active),
            #[cfg(not(all(target_os = "linux", feature = "real")))]
            Decoder::Player(player) => {
                if active {
                    player.play();
                } else {
                    player.pause();
                }
            }
            #[cfg(test)]
            Decoder::Fake(player) => player.set(active),
        }
    }

    fn failed(&self) -> bool {
        match self {
            #[cfg(all(target_os = "linux", feature = "real"))]
            Decoder::Builtin(film) => film.failed(),
            #[cfg(not(all(target_os = "linux", feature = "real")))]
            Decoder::Player(player) => matches!(player.state(), rune::PlayerState::Failed(_)),
            #[cfg(test)]
            Decoder::Fake(fake) => fake.failed.load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    fn film(&self) -> Option<FilmRef<'_>> {
        match self {
            #[cfg(all(target_os = "linux", feature = "real"))]
            Decoder::Builtin(film) => Some(FilmRef::Pixels(&film.pixels)),
            #[cfg(not(all(target_os = "linux", feature = "real")))]
            Decoder::Player(player) => Some(FilmRef::Player(player)),
            #[cfg(test)]
            Decoder::Fake(fake) => fake.pixels.as_ref().map(FilmRef::Pixels),
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct FakeDecoder {
    calls: Mutex<Vec<&'static str>>,
    playing: std::sync::atomic::AtomicBool,
    failed: std::sync::atomic::AtomicBool,
    pixels: Option<rune::Pixels>,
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

    fn fail(&self) {
        self.failed.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

enum State {
    Loading(Arc<()>),
    Absent,
    Failed(Instant),
    Ready(Decoder),
}

struct Entry {
    key: String,
    state: State,
    visible: bool,
    hidden_since: Option<Instant>,
    /// On-disk file behind a ready/failed loop, evicted if decoding fails.
    cache_path: Option<PathBuf>,
}

pub struct Films {
    entries: Vec<Entry>,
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
        #[cfg(all(target_os = "linux", feature = "real"))]
        {
            false
        }
        #[cfg(not(all(target_os = "linux", feature = "real")))]
        {
            DECODER.get() == Some(&false)
        }
    }

    pub fn get(&self, key: &str) -> Option<Option<FilmRef<'_>>> {
        let entry = self.entries.iter().find(|entry| entry.key == key)?;
        Some(match &entry.state {
            State::Ready(decoder) => decoder.film(),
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
        for entry in &self.entries {
            if let State::Ready(decoder) = &entry.state {
                decoder.set_active(active && entry.visible);
            }
        }
    }

    pub fn is_loading(&self, key: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.key == key && matches!(entry.state, State::Loading(_)))
    }

    /// Cancels every in-flight request for `key` without touching a ready loop.
    pub fn cancel_loading(&mut self, key: &str) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|entry| !(entry.key == key && matches!(entry.state, State::Loading(_))));
        self.entries.len() != before
    }

    /// Tracks whether the layer showing this loop is on screen. Offscreen loading requests are
    /// cancelled immediately; ready decoders pause and are released after a short linger.
    pub fn set_visible(&mut self, key: &str, visible: bool) {
        if !visible && self.cancel_loading(key) {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            if entry.visible == visible {
                return;
            }
            entry.visible = visible;
            entry.hidden_since = (!visible).then(Instant::now);
            if let State::Ready(decoder) = &entry.state {
                decoder.set_active(self.active && visible);
            }
        }
    }

    /// Reports failed decoders, re-arms failed-download retry timers and releases offscreen
    /// loops. While the window is hidden, both render-only retry work and its wakeups stay
    /// asleep until shown.
    pub fn tick(&mut self, tx: &mut Tx, rendering: bool) -> bool {
        if !rendering {
            return false;
        }
        let now = Instant::now();
        let before = self.entries.len();
        let mut failed = false;
        self.entries.retain_mut(|entry| {
            if let State::Ready(decoder) = &entry.state
                && decoder.failed()
            {
                failed = true;
                if let Some(path) = entry.cache_path.take() {
                    let _ = std::fs::remove_file(path);
                }
                entry.state = State::Failed(now + RETRY_DELAY);
            }
            if let State::Failed(at) = &entry.state {
                if *at <= now {
                    return false;
                }
                tx.wake_after(*at - now);
            }
            if entry
                .hidden_since
                .is_some_and(|at| now.duration_since(at) >= HIDDEN_LINGER)
            {
                return false;
            }
            true
        });
        failed || self.entries.len() != before
    }
}

impl Lyra {
    pub fn can_animate(&self, target: &MotionTarget) -> bool {
        matches!(self.animated_artwork_px, 486 | 768 | 1080)
            && self.media_cache_gib != 0
            && self.window_visible
            && !self.reduce_motion
            && !self.be.mock
            && !self.films.decoder_missing()
            && match target {
                MotionTarget::Song(id) => !id.is_empty() && !lyra_core::is_library_song_id(id),
                MotionTarget::Artist(id) => !id.is_empty() && !id.starts_with("r."),
                MotionTarget::Playlist(id) => !id.is_empty() && !id.starts_with("p."),
            }
    }

    pub fn want_film(&mut self, key: String, target: MotionTarget) {
        if !self.can_animate(&target) || self.films.get(&key).is_some() {
            return;
        }
        if self.films.entries.len() >= MAX_FILMS {
            self.films.entries.remove(0);
        }
        // Dropping the slot cancels subsequent requests and invalidates late completions,
        // even when the same cover is immediately requested again.
        let token = Arc::new(());
        let job = Arc::downgrade(&token);
        let completion = job.clone();
        self.films.entries.push(Entry {
            key: key.clone(),
            state: State::Loading(token),
            visible: true,
            hidden_since: None,
            cache_path: None,
        });
        let side = self.animated_artwork_px;
        let offline = self.offline_mode;
        self.spawn(
            "animated cover",
            move |be| load(be, &key, &target, side, offline, || job.strong_count() != 0),
            move |s, result| {
                let Some(token) = completion.upgrade() else {
                    return false;
                };
                let motion = s.motion_allowed();
                let Some(index) = s.films.entries.iter().position(
                    |entry| matches!(&entry.state, State::Loading(slot) if Arc::ptr_eq(slot, &token)),
                ) else {
                    return false;
                };
                let visible = s.films.entries[index].visible;
                let (state, cache_path) = match result {
                    Ok(Some(path)) => {
                        let state = State::Ready(Decoder::open(path.clone(), motion && visible));
                        (state, Some(path))
                    }
                    Ok(None) => (State::Absent, None),
                    Err(()) => (State::Failed(Instant::now() + RETRY_DELAY), None),
                };
                s.films.entries[index].state = state;
                s.films.entries[index].cache_path = cache_path;
                s.films.set_active(motion);
                true
            },
        );
    }

    /// Updates the visibility of a loop's on-screen layer and schedules offscreen cleanup.
    pub fn set_film_visible(&mut self, key: &str, visible: bool, tx: &mut Tx) {
        let was_visible = self
            .films
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .is_some_and(|entry| entry.visible);
        self.films.set_visible(key, visible);
        if was_visible && !visible {
            tx.wake_after(HIDDEN_LINGER + Duration::from_millis(50));
        }
    }

    /// Called when a request-only layer scrolls off or unmounts. It cancels a still-loading
    /// request but never pauses a loop that has already become ready.
    pub fn cancel_film_loading(&mut self, key: &str) {
        self.films.cancel_loading(key);
    }
}

/// A successful miss (no editorial video or an offline miss) lasts until the slot
/// is reset. Transport and storage failures get another chance while still visible.
#[cfg(feature = "real")]
fn load(
    be: &Backend,
    key: &str,
    target: &MotionTarget,
    side: u32,
    offline: bool,
    active: impl Fn() -> bool,
) -> Result<Option<PathBuf>, ()> {
    let cache = lyra_player::media_cache::Cover::new(key, side).ok_or(())?;
    if !active() {
        return Ok(None);
    }
    let cached = cache.read(hls::MAX_FILM);
    #[cfg(all(target_os = "linux", feature = "real"))]
    let cached = cached.and_then(|path| {
        let valid = std::fs::read(&path).is_ok_and(|bytes| decode::check(&bytes));
        if valid {
            Some(path)
        } else {
            cache.forget(&path);
            None
        }
    });
    if cached.is_none() && offline {
        return Ok(None);
    }
    if !decoder_available().ok_or(())? || !active() {
        return Ok(None);
    }
    if cached.is_some() {
        return Ok(cached);
    }
    let Some(cover) = be.catalog.motion_cover(target).map_err(|_| ())? else {
        return Ok(None);
    };
    let Some(bytes) = hls::download(&cover.master, side, &active)? else {
        return Ok(None);
    };
    #[cfg(all(target_os = "linux", feature = "real"))]
    if !decode::check(&bytes) {
        return Ok(None);
    }
    if !active() {
        return Ok(None);
    }
    cache.store(&bytes).map_err(|_| ())
}

#[cfg(not(feature = "real"))]
fn load(
    _: &Backend,
    _: &str,
    _: &MotionTarget,
    _: u32,
    _: bool,
    _: impl Fn() -> bool,
) -> Result<Option<PathBuf>, ()> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Load;
    use std::sync::mpsc;

    fn ready_fake(fake: &Arc<FakeDecoder>, visible: bool) -> Entry {
        Entry {
            key: "cover".into(),
            state: State::Ready(Decoder::Fake(fake.clone())),
            visible,
            hidden_since: None,
            cache_path: None,
        }
    }

    #[test]
    fn only_failed_requests_expire_and_reset_cancels_inflight_work() {
        let token = Arc::new(());
        let job = Arc::downgrade(&token);
        let mut films = Films {
            entries: vec![
                Entry {
                    key: "loading".into(),
                    state: State::Loading(token),
                    visible: true,
                    hidden_since: None,
                    cache_path: None,
                },
                Entry {
                    key: "missing".into(),
                    state: State::Absent,
                    visible: true,
                    hidden_since: None,
                    cache_path: None,
                },
                Entry {
                    key: "retry".into(),
                    state: State::Failed(Instant::now()),
                    visible: true,
                    hidden_since: None,
                    cache_path: None,
                },
                Entry {
                    key: "later".into(),
                    state: State::Failed(Instant::now() + RETRY_DELAY),
                    visible: true,
                    hidden_since: None,
                    cache_path: None,
                },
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
        app.films.entries.push(ready_fake(&fake, true));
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
        assert!(app.can_animate(&MotionTarget::Song("123".into())));
        app.reduce_motion = true;
        assert!(!app.motion_allowed());
        assert!(!app.can_animate(&MotionTarget::Song("123".into())));
        app.reduce_motion = false;
        assert!(app.motion_allowed());
        assert!(app.can_animate(&MotionTarget::Song("123".into())));
    }

    #[test]
    fn hidden_window_requests_no_animated_cover_decoder() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.be.mock = false;
        app.animated_artwork_px = 486;
        app.media_cache_gib = 1;
        let target = lyra_core::MotionTarget::Song("123".into());
        assert!(app.can_animate(&target));
        app.set_window_visible(false, &mut Tx::default());
        assert!(!app.can_animate(&target));
        app.want_film("cover".into(), target.clone());
        assert!(
            app.films.get("cover").is_none(),
            "hidden window must not load an animated-cover decoder"
        );
        app.set_window_visible(true, &mut Tx::default());
        assert!(app.can_animate(&target));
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
        app.films.entries.push(Entry {
            key: "later".into(),
            state: State::Failed(Instant::now() + RETRY_DELAY),
            visible: true,
            hidden_since: None,
            cache_path: None,
        });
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
        app.films.entries.push(Entry {
            key: "offline".into(),
            state: State::Absent,
            visible: true,
            hidden_since: None,
            cache_path: None,
        });
        app.toggle_offline_mode();
        assert!(app.films.get("offline").is_none());
    }

    #[test]
    fn policy_blocks_requests_before_the_probe() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.be.mock = false;
        assert!(!app.can_animate(&MotionTarget::Song("123".into())));
        app.animated_artwork_px = 486;
        assert!(app.can_animate(&MotionTarget::Song("123".into())));
        assert!(!app.can_animate(&MotionTarget::Song("i.local".into())));
        assert!(app.can_animate(&MotionTarget::Artist("5468295".into())));
        assert!(!app.can_animate(&MotionTarget::Artist("r.123".into())));
        assert!(app.can_animate(&MotionTarget::Playlist("pl.abc".into())));
        assert!(!app.can_animate(&MotionTarget::Playlist("p.123".into())));
        app.reduce_motion = true;
        assert!(!app.can_animate(&MotionTarget::Song("123".into())));
        app.reduce_motion = false;
        app.media_cache_gib = 0;
        assert!(!app.can_animate(&MotionTarget::Song("123".into())));
    }

    #[test]
    fn per_cover_visibility_pauses_and_offscreen_loops_linger_then_release() {
        let fake = Arc::new(FakeDecoder::default());
        let mut films = Films {
            entries: vec![ready_fake(&fake, true)],
            active: true,
        };
        films.set_visible("cover", false);
        assert!(!fake.playing());
        let mut tx = Tx::default();
        assert!(!films.tick(&mut tx, true), "kept during linger");
        films.set_visible("cover", true);
        assert!(fake.playing());

        films.set_visible("cover", false);
        films.entries[0].hidden_since = Some(Instant::now() - HIDDEN_LINGER * 2);
        assert!(films.tick(&mut tx, true));
        assert!(films.get("cover").is_none(), "released after linger");
    }

    #[test]
    fn offscreen_cleanup_and_failed_retries_stay_asleep_while_hidden() {
        let mut films = Films {
            entries: vec![Entry {
                key: "cover".into(),
                state: State::Absent,
                visible: false,
                hidden_since: Some(Instant::now() - HIDDEN_LINGER * 2),
                cache_path: None,
            }],
            active: true,
        };
        let mut tx = Tx::default();
        assert!(!films.tick(&mut tx, false));
        assert!(films.get("cover").is_some());
        assert!(films.tick(&mut tx, true));
        assert!(films.get("cover").is_none());
    }

    #[test]
    fn gate_wakes_immediately_on_pause_resume_and_stop() {
        let gate = Arc::new(Gate::new(true));
        let (started, start_rx) = mpsc::channel();
        let (paused, pause_rx) = mpsc::channel();
        let (resumed, resume_rx) = mpsc::channel();
        let (done, stopped_rx) = mpsc::channel();
        let worker = gate.clone();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            let due = Instant::now() + Duration::from_secs(30);
            paused.send(worker.wait_until(due)).unwrap();
            resumed.send(worker.wait_active()).unwrap();
            let _ = done.send(worker.wait_until(Instant::now() + Duration::from_secs(30)));
        });
        start_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        gate.set_active(false);
        assert!(!pause_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        gate.set_active(true);
        assert!(resume_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        gate.stop();
        assert!(
            !stopped_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("gate wait did not stop in time")
        );
        drop(thread);
    }

    #[cfg(all(target_os = "linux", feature = "real"))]
    #[test]
    fn at_most_four_films_are_kept() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.be.mock = false;
        app.animated_artwork_px = 486;
        for i in 0..6 {
            app.want_film(
                format!("art-{i}"),
                MotionTarget::Song(format!("{}", 1000 + i)),
            );
        }
        assert_eq!(app.films.entries.len(), MAX_FILMS);
        assert!(app.films.get("art-0").is_none());
        assert!(app.films.get("art-1").is_none());
        for i in 2..6 {
            assert!(app.films.get(&format!("art-{i}")).is_some());
        }
    }
    #[cfg(all(target_os = "linux", feature = "real"))]
    #[test]
    fn film_loader_uses_typed_mock_metadata_for_artists_and_playlists() {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.be.mock = false;
        app.animated_artwork_px = 486;
        app.want_film(
            "motion-test-a0".into(),
            MotionTarget::Artist("artist-0".into()),
        );
        app.want_film(
            "motion-test-a1".into(),
            MotionTarget::Artist("artist-1".into()),
        );
        app.want_film(
            "motion-test-p0".into(),
            MotionTarget::Playlist("pl-0".into()),
        );
        app.want_film(
            "motion-test-p1".into(),
            MotionTarget::Playlist("pl-1".into()),
        );
        let state = |key: &str| {
            app.films
                .entries
                .iter()
                .find(|entry| entry.key == key)
                .map(|entry| &entry.state)
        };
        assert!(
            matches!(state("motion-test-a0"), Some(State::Failed(_))),
            "animated mock artist reaches the HLS loader"
        );
        assert!(matches!(state("motion-test-a1"), Some(State::Absent)));
        assert!(matches!(state("motion-test-p0"), Some(State::Failed(_))));
        assert!(matches!(state("motion-test-p1"), Some(State::Absent)));
    }
    #[test]
    fn loading_requests_cancel_offscreen_and_unmounted_without_touching_ready_films() {
        let token = Arc::new(());
        let weak = Arc::downgrade(&token);
        let mut films = Films {
            entries: vec![Entry {
                key: "loading".into(),
                state: State::Loading(token),
                visible: true,
                hidden_since: None,
                cache_path: None,
            }],
            active: true,
        };
        films.set_visible("loading", false);
        assert!(films.get("loading").is_none());
        assert!(
            weak.upgrade().is_none(),
            "stale load completion is invalidated"
        );

        let fake = Arc::new(FakeDecoder::default());
        fake.set(true);
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.films.entries.push(ready_fake(&fake, true));
        app.cancel_film_loading("cover");
        assert!(app.films.get("cover").is_some());
        assert!(
            fake.playing(),
            "a ready film is not paused by request cleanup"
        );
    }

    #[test]
    fn failed_decoder_evicts_cached_film_and_arms_retry() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();
        let fake = Arc::new(FakeDecoder::default());
        fake.fail();
        let mut films = Films {
            entries: vec![Entry {
                key: "cover".into(),
                state: State::Ready(Decoder::Fake(fake.clone())),
                visible: true,
                hidden_since: None,
                cache_path: Some(path.clone()),
            }],
            active: true,
        };
        let mut tx = Tx::default();
        assert!(films.tick(&mut tx, true));
        assert!(!path.exists(), "corrupt cached film was evicted");
        assert!(matches!(
            films.entries.first().map(|entry| &entry.state),
            Some(State::Failed(_))
        ));
        assert!(
            films
                .entries
                .first()
                .is_some_and(|entry| entry.cache_path.is_none())
        );
        assert!(!films.tick(&mut tx, true));
        assert!(matches!(
            films.entries.first().map(|entry| &entry.state),
            Some(State::Failed(_))
        ));
    }

    fn fixture_pixels() -> rune::Pixels {
        rune::Pixels::from_rgba(
            2,
            2,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        )
    }

    fn fixture_app() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.be.mock = false;
        app.animated_artwork_px = 486;
        app.media_cache_gib = 1;
        app.reduce_motion = false;
        app.window_visible = true;
        app.window_focused = true;
        app
    }

    fn seed_ready_film(app: &mut Lyra, key: &str) -> Arc<FakeDecoder> {
        let fake = Arc::new(FakeDecoder {
            pixels: Some(fixture_pixels()),
            ..Default::default()
        });
        app.films.entries.push(Entry {
            key: key.into(),
            state: State::Ready(Decoder::Fake(fake.clone())),
            visible: true,
            hidden_since: None,
            cache_path: None,
        });
        fake
    }

    fn fixture_artwork(index: usize) -> lyra_core::Artwork {
        lyra_core::Artwork {
            url_template: format!("fixture-art-{index}"),
            width: 600,
            height: 600,
            ..Default::default()
        }
    }

    fn decode_fixture_art(app: &mut Lyra, index: usize, art: &lyra_core::Artwork) {
        let mock = Backend::mock();
        let url = format!("mock://art/{index}/600x600");
        let decoded = crate::art::fetch(
            &mock,
            &art.url_template,
            &url,
            crate::art::LARGE,
            false,
            false,
        )
        .expect("deterministic mock artwork");
        app.art
            .finish(art.url_template.clone(), crate::art::LARGE, Some(decoded));
    }

    fn fixture_artist_page() -> (Lyra, lyra_core::Artwork, Arc<FakeDecoder>) {
        let mut app = fixture_app();
        let art = fixture_artwork(0);
        decode_fixture_art(&mut app, 0, &art);
        let fake = seed_ready_film(&mut app, &art.url_template);
        app.artists.insert(
            "5468295".into(),
            Load::Ready(lyra_core::Artist {
                id: "5468295".into(),
                name: "Fixture Artist".into(),
                artwork: Some(art.clone()),
                banner: None,
                ..lyra_core::Artist::default()
            }),
        );
        app.page = crate::app::Page::Artist("5468295".into());
        (app, art, fake)
    }

    #[test]
    fn ready_artist_portrait_renders_the_animated_layer_in_the_real_ui() {
        let (app, art, _) = fixture_artist_page();
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        rt.frame(0.0);
        for _ in 0..4 {
            rt.frame(0.02);
        }
        let key = format!("film-{}", art.url_template);
        assert!(
            rt.find(&key).is_some(),
            "ready artist portrait film layer must render"
        );
        let (rect, _) = rt.presented(&key).expect("presented artist film layer");
        assert!(rect[2] > 0.0 && rect[3] > 0.0);
        assert!(
            rt.find(&format!("want-film-{}", art.url_template))
                .is_none()
        );
    }

    #[test]
    fn ready_catalog_playlist_cover_renders_the_animated_layer_in_the_real_ui() {
        let mut app = fixture_app();
        let art = fixture_artwork(10);
        decode_fixture_art(&mut app, 10, &art);
        let _ = seed_ready_film(&mut app, &art.url_template);
        app.playlists.insert(
            "pl.fixture".into(),
            Load::Ready(lyra_core::Playlist {
                id: "pl.fixture".into(),
                title: "Fixture Mix".into(),
                curator: "Editorial".into(),
                artwork: Some(art.clone()),
                is_library: false,
                in_library: false,
                ..lyra_core::Playlist::default()
            }),
        );
        app.page = crate::app::Page::Playlist("pl.fixture".into());
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        rt.frame(0.0);
        for _ in 0..4 {
            rt.frame(0.02);
        }
        let key = format!("film-{}", art.url_template);
        assert!(
            rt.find(&key).is_some(),
            "ready catalog playlist film layer must render"
        );
        let (rect, _) = rt.presented(&key).expect("presented playlist film layer");
        assert!(rect[2] > 0.0 && rect[3] > 0.0);
    }

    #[test]
    fn navigating_away_unmounts_and_pauses_then_releases_a_ready_film() {
        let (app, art, fake) = fixture_artist_page();
        fake.set(true);
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        rt.frame(0.0);
        assert!(fake.playing());
        rt.update(|s, _| s.go(crate::app::Page::Settings));
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert!(
            !fake.playing(),
            "on_unmount must pause a ready film after real navigation"
        );
        assert!(
            rt.state
                .films
                .entries
                .iter()
                .find(|entry| entry.key == art.url_template)
                .is_some_and(|entry| entry.hidden_since.is_some())
        );
        rt.update(|s, tx| {
            if let Some(entry) = s
                .films
                .entries
                .iter_mut()
                .find(|entry| entry.key == art.url_template)
            {
                entry.hidden_since = Some(Instant::now() - HIDDEN_LINGER * 2);
            }
            let _ = s.films.tick(tx, true);
        });
        assert!(
            rt.state.films.get(&art.url_template).is_none(),
            "offscreen film is released after its linger"
        );
    }
    #[test]
    fn unmounting_a_loading_request_layer_cancels_stale_loading() {
        let (mut app, art, _) = fixture_artist_page();
        app.films.entries.clear();
        app.sync = false;
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        rt.frame(0.0);
        let request_key = format!("want-film-{}", art.url_template);
        assert!(rt.find(&request_key).is_some());

        let token = Arc::new(());
        let weak = Arc::downgrade(&token);
        let key = art.url_template.clone();
        rt.update(move |s, _| {
            s.films.entries.clear();
            s.films.entries.push(Entry {
                key: key.clone(),
                state: State::Loading(token),
                visible: true,
                hidden_since: None,
                cache_path: None,
            });
        });
        rt.frame(0.02);
        assert!(
            rt.state.films.is_loading(&art.url_template),
            "a loading layer stays mounted across unrelated rebuilds"
        );
        rt.update(|s, _| s.go(crate::app::Page::Settings));
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert!(rt.state.films.get(&art.url_template).is_none());
        assert!(weak.upgrade().is_none());
    }
}
