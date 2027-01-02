//! Lyra's playback service, entirely in this process: [`lyra_core::Playback`] over
//! `lyra-stream` (catalog, HLS, fMP4, CBCS), `lyra-fairplay` (keys and the Apple ID
//! session) and `lyra-audio` (decoding and PipeWire).
//!
//! FairPlay's native libraries cannot run their exit handlers cleanly, so the app ends
//! with [`exit`] instead of returning from `main`.
#![forbid(unsafe_code)]

mod adapt;
mod analysis;
mod downloads;
pub mod loudness_cache;
mod prebuffer;
mod recent;
pub mod sound;

use adapt::{Live, Renditions, Supervisor};
use analysis::{Analyses, Lookup};
pub use downloads::{OFFLINE_LEASE_TTL_SECS, OfflineStatus, download_store, media_cache};
use loudness_cache::{CacheSaver, LoudnessCache};
use lyra_audio::{
    ChannelLayout, Decoder, Equalizer, Handoff, Loudness, LoudnessMatch, Mix, Output, Player,
    PlayerState as AudioState, QueueHandle,
};
use lyra_core::{
    AudioOutputDevice, Blend, Credentials, DrmAccount, DrmAuthStep, EqualizerMode,
    EqualizerSettings, Error, Failure, LosslessStatus, LoudnessSettings, OutputKind, Playback,
    PlaybackPref, PlayerState, PlayerStatus, QualityPref, Result, SingAlongSettings, SpatialMode,
    StreamQuality, Track, TransitionMode,
};
use lyra_fairplay::{Account, Decryptor, FairPlay, Paths};
use lyra_stream::{
    fmp4::SoundCheck,
    library::LibraryReader,
    meter::Meter,
    stream::{AudioStream, Canceller, Codec, Track as StreamTrack, Want, WeakCanceller},
};
use prebuffer::Prebuffer;
use recent::Recent;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

/// Reserves process-wide runtime resources needed before FairPlay loads. Call early in `main`.
pub fn init_runtime() {
    lyra_fairplay::init_runtime();
}

/// End the process without running the FairPlay libraries' exit handlers.
pub fn exit(code: i32) -> ! {
    lyra_fairplay::exit(code)
}

/// How long `play` waits for a saved session that is still starting. FairPlay
/// usually starts in ~3 s but can take 25 s or more on a lossy network.
const RESTORE_WAIT: Duration = Duration::from_secs(60);
/// Resolved upcoming tracks kept for a quick start.
const PREFETCH_TRACKS: usize = 3;
/// How often work waiting on a retiring player or un-signalled test closure polls.
const POLL: Duration = Duration::from_millis(20);
/// Reuse a recent PipeWire sink snapshot across rapid skips/seeks (auto-invalidated on sink loss).
pub(crate) const DEVICE_CACHE_TTL: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Event-driven wakeup counter shared by workers, cancellers and the playback monitor,
/// eliminating periodic polling while keeping cancellation immediate.
#[derive(Clone, Default)]
pub(crate) struct Signal(Arc<(Mutex<u64>, Condvar)>);

impl Signal {
    pub(crate) fn stamp(&self) -> u64 {
        *lock(&self.0.0)
    }

    pub(crate) fn notify(&self) {
        *lock(&self.0.0) += 1;
        self.0.1.notify_all();
    }

    pub(crate) fn wait_since(&self, seen: u64, timeout: Option<Duration>) {
        let g = lock(&self.0.0);
        if *g != seen {
            return;
        }
        match timeout {
            Some(dur) => drop(self.0.1.wait_timeout_while(g, dur, |v| *v == seen)),
            None => drop(self.0.1.wait_while(g, |v| *v == seen)),
        }
    }
}

/// Ends a track's waits on the network and on FairPlay key retries when it stops or is
/// dropped, so its threads exit at once rather than after a stall timeout or retry budget.
struct Cancel {
    keys: lyra_fairplay::Canceller,
    /// Set once the stream opened. Weak, so a retired stream's buffer is freed with it.
    download: Option<WeakCanceller>,
}

impl Cancel {
    pub(crate) fn keys(keys: lyra_fairplay::Canceller) -> Self {
        Self {
            keys,
            download: None,
        }
    }

    fn cancel(&self) {
        self.keys.cancel();
        if let Some(download) = &self.download {
            download.cancel();
        }
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The [`Cancel`]s of every stream one player opened: its own, and those its supervisor
/// opened to switch renditions. Cancelling also stops the monitor immediately.
#[derive(Default)]
struct Cancels {
    stopped: AtomicBool,
    list: Mutex<Vec<Cancel>>,
    pub(crate) wake: Signal,
}

impl Cancels {
    fn with_wake(wake: Signal) -> Arc<Self> {
        Arc::new(Self {
            wake,
            ..Self::default()
        })
    }

    /// Keeps `cancel` for [`cancel`](Self::cancel), or cancels it at once after that.
    /// Entries whose stream is gone are dropped, so a long track that switches renditions
    /// many times keeps only the live ones.
    fn add(&self, cancel: Cancel) {
        let mut list = lock(&self.list);
        if self.is_stopped() {
            cancel.cancel();
            return;
        }
        list.retain(|c| !c.download.as_ref().is_some_and(WeakCanceller::is_gone));
        list.push(cancel);
    }

    fn cancel(&self) {
        let list = lock(&self.list);
        self.stopped.store(true, Ordering::Release);
        for cancel in list.iter() {
            cancel.cancel();
        }
        drop(list);
        self.wake.notify();
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn wait(&self, dur: Duration) {
        let seen = self.wake.stamp();
        if !self.is_stopped() {
            self.wake.wait_since(seen, Some(dur));
        }
    }
}

/// Album/sequencing metadata kept per track so Crossfade/AutoMix can detect sequential
/// same-album transitions cleanly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrackMeta {
    pub id: String,
    pub album_id: Option<String>,
    pub album: String,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
}

impl TrackMeta {
    pub(crate) fn from_track(track: &Track) -> Self {
        Self {
            id: track.id.clone(),
            album_id: track.album_id.clone(),
            album: track.album.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
        }
    }

    pub(crate) fn same_album_sequential(&self, next: &Self) -> bool {
        let same_album = match (&self.album_id, &next.album_id) {
            (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a == b,
            _ => !self.album.is_empty() && self.album == next.album,
        };
        if !same_album {
            return false;
        }
        match (self.track_number, next.track_number) {
            (Some(a), Some(b)) => {
                let same_disc = self.disc_number.unwrap_or(1) == next.disc_number.unwrap_or(1);
                let next_disc_first = next.disc_number == self.disc_number.map(|d| d + 1) && b == 1;
                (same_disc && b == a + 1) || next_disc_first
            }
            _ => true,
        }
    }
}

/// Live quality/rendition replacement queued for a seamlessly promoted Track B.
pub(crate) struct LiveUpdate {
    pub want: Want,
    pub quality: StreamQuality,
    pub renditions: Renditions,
    pub download: Option<Canceller>,
}

/// Resolves per-track loudness in priority order:
/// 1. Cached measured EBU R128 LUFS from [`LoudnessCache`]
/// 2. Apple `iTunNORM` Sound Check metadata from fMP4 `moov`
/// 3. `None` (triggers online EBU R128 measurement + conservative adaptive leveling)
pub(crate) fn resolve_known_loudness(
    cache: &Mutex<LoudnessCache>,
    track_id: &str,
    mix: Mix,
    layout: ChannelLayout,
    sound_check: Option<SoundCheck>,
) -> Option<Loudness> {
    if let Some((integrated_lufs, peak)) =
        lock(cache).get(&loudness_cache::key(track_id, mix, layout))
    {
        return Some(Loudness {
            integrated_lufs,
            peak: Some(peak),
        });
    }
    sound_check.map(|sc| Loudness {
        integrated_lufs: lyra_core::DEFAULT_TARGET_LUFS - sc.gain_db,
        peak: sc.peak,
    })
}

/// A cached measurement is only used for fixed Atmos matching when it was explicitly proven to
/// cover the full track, not merely when a legacy coverage value looks high.
fn reliable_measurement(cache: &mut LoudnessCache, key: &str) -> Option<(f32, f32)> {
    if cache.is_complete(key)
        && cache
            .coverage(key)
            .is_some_and(|c| c >= FULL_TRACK_MIN_COVERAGE)
    {
        cache.get(key)
    } else {
        None
    }
}

/// Resolves a fixed, peak-bounded level match for an Atmos rendition, relative to the same
/// track's stereo master level. Both the rendition's render-specific measurement and the
/// same-id stereo reference must be proven full-track measurements; Apple `iTunNORM` metadata
/// is never used as a fallback here. The rendition's own measurement is required, so a first
/// play never gets a blind boost.
pub(crate) fn resolve_loudness_match(
    cache: &Mutex<LoudnessCache>,
    track_id: &str,
    mix: Mix,
    layout: ChannelLayout,
) -> Option<LoudnessMatch> {
    if mix != Mix::Atmos {
        return None;
    }
    let mut cache = lock(cache);
    let (render_lufs, render_peak) =
        reliable_measurement(&mut cache, &loudness_cache::key(track_id, mix, layout))?;
    let (reference_lufs, _) = reliable_measurement(
        &mut cache,
        &loudness_cache::key(track_id, Mix::Stereo, ChannelLayout::Stereo),
    )?;
    let gain_db = lyra_audio::compute_match_gain_db(render_lufs, Some(render_peak), reference_lufs);
    gain_db.is_finite().then_some(LoudnessMatch { gain_db })
}

/// Maximum playback start offset (`2 s`) eligible to save a live loudness measurement to cache.
const MAX_CACHE_START_OFFSET: Duration = Duration::from_millis(2_000);
/// Minimum track duration fraction (`90%`) required to persist an ordinary live loudness
/// measurement.
const MIN_CACHE_COVERAGE: f32 = 0.90;
/// Minimum track duration fraction (`99%`) required to prove a measurement covers the whole
/// track for fixed Atmos matching.
const FULL_TRACK_MIN_COVERAGE: f32 = 0.99;

/// Evaluates whether a live EBU R128 loudness measurement is eligible to be persisted to
/// [`LoudnessCache`] and returns its coverage fraction (`0.0..=1.0`).
///
/// Prevents cache poisoning on seeks to intros/outros and short skips:
/// - Playback must have started near the beginning (`start <= 2_000 ms`).
/// - When duration is known, coverage must be `>= 90%` (and if Apple `iTunNORM` Sound Check
///   is present, natural EOF must be reached so a partial snippet never replaces full-track `iTunNORM`).
/// - When duration is unknown, natural EOF must be reached.
pub(crate) fn eligible_loudness_coverage(
    start: Duration,
    measured_secs: f32,
    duration: Duration,
    reached_eof: bool,
    has_sound_check: bool,
) -> Option<f32> {
    if start > MAX_CACHE_START_OFFSET || !measured_secs.is_finite() || measured_secs < 0.4 {
        return None;
    }
    if duration.is_zero() {
        if reached_eof && (!has_sound_check || measured_secs >= 5.0) {
            return Some(1.0);
        }
        return None;
    }
    let total_secs = duration.as_secs_f32();
    if !total_secs.is_finite() || total_secs <= 0.0 {
        return None;
    }
    let coverage = (measured_secs / total_secs).clamp(0.0, 1.0);
    if coverage < MIN_CACHE_COVERAGE {
        return None;
    }
    if has_sound_check && !reached_eof {
        return None;
    }
    Some(coverage)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_measurement_if_eligible(
    cache: &Mutex<LoudnessCache>,
    track_id: &str,
    mix: Mix,
    layout: ChannelLayout,
    integrated_lufs: f32,
    peak: f32,
    start: Duration,
    measured_secs: f32,
    duration: Duration,
    reached_eof: bool,
    has_sound_check: bool,
) -> bool {
    let Some(coverage) =
        eligible_loudness_coverage(start, measured_secs, duration, reached_eof, has_sound_check)
    else {
        return false;
    };
    let key = loudness_cache::key(track_id, mix, layout);
    // Active/live measurements never carry completion provenance, even when playback finishes.
    lock(cache).record_with_coverage(key, integrated_lufs, peak, coverage)
}

pub(crate) fn record_completed_if_eligible(
    cache: &Mutex<LoudnessCache>,
    m: &lyra_audio::CompletedMeasurement,
) -> bool {
    let Some(coverage) = eligible_loudness_coverage(
        m.start_offset,
        m.measured_secs,
        m.duration.unwrap_or(Duration::ZERO),
        m.complete,
        m.has_sound_check,
    ) else {
        return false;
    };
    let complete = m.complete
        && m.start_offset.is_zero()
        && m.duration.is_some_and(|d| !d.is_zero())
        && coverage >= FULL_TRACK_MIN_COVERAGE;
    let key = loudness_cache::key(&m.track_id, m.mix, m.layout);
    lock(cache).record_with_provenance(key, m.integrated_lufs, m.peak, coverage, complete)
}

/// Metadata consumed by `Current::sync_transition` when PipeWire crosses into Track B.
pub(crate) struct PromotedCurrent {
    pub id: String,
    pub meta: TrackMeta,
    pub duration: Duration,
    pub downloaded: bool,
}

/// Monitor/supervisor state consumed by `Prebuffer::sync_transition` when Track B starts.
pub(crate) struct PromotedMonitor {
    #[allow(dead_code)]
    pub id: String,
    pub meta: TrackMeta,
    pub duration: Duration,
    pub handoff: Handoff,
    pub download: Option<Canceller>,
    pub layout: ChannelLayout,
}

#[derive(Default)]
pub(crate) struct TransitionBridgeState {
    pub enqueued: u64,
    pub live_transitions: u64,
    pub queued_id: Option<String>,
    pub queued_generation: Option<u64>,
    pub next_cancel: Option<Arc<Cancels>>,
    pub active_cancels: Vec<Arc<Cancels>>,
    pub pending_live: VecDeque<LiveUpdate>,
    pub for_player: VecDeque<PromotedCurrent>,
    pub for_monitor: VecDeque<PromotedMonitor>,
}

impl TransitionBridgeState {
    fn drop_queued_entries(&mut self) {
        self.for_player.pop_back();
        self.for_monitor.pop_back();
        self.pending_live.pop_back();
    }
}

/// Shared seamless-transition coordinator between `Current` and the background monitor.
pub(crate) struct TransitionBridge {
    pub queue: QueueHandle,
    pub state: Mutex<TransitionBridgeState>,
}

impl TransitionBridge {
    fn new(queue: QueueHandle) -> Self {
        Self {
            queue,
            state: Mutex::new(TransitionBridgeState::default()),
        }
    }

    /// Applies any completed audible transitions to `live` (idempotent across callers).
    pub(crate) fn sync_live(&self, live: &Mutex<Live>) {
        let seen = self.queue.transitions();
        let mut updates = Vec::new();
        {
            let mut st = lock(&self.state);
            while st.live_transitions < seen {
                st.live_transitions += 1;
                if let Some(u) = st.pending_live.pop_front() {
                    updates.push(u);
                }
            }
        }
        if let Some(last) = updates.pop() {
            let mut live = lock(live);
            live.want = last.want;
            live.quality = last.quality;
            live.renditions = last.renditions;
            live.download = last.download;
        }
    }

    /// Cancels an unconsumed queued Track B if the queue changed before the transition began.
    pub(crate) fn clear_pending(&self) -> bool {
        let mut st = lock(&self.state);
        if !self.queue.clear_next() {
            return false;
        }
        st.enqueued = st.enqueued.saturating_sub(1);
        st.drop_queued_entries();
        if let Some(cancel) = st.next_cancel.take() {
            cancel.cancel();
        }
        st.queued_id = None;
        st.queued_generation = None;
        true
    }

    /// Cancels every promoted/active transition stream (used when stopping or dropping `Current`).
    pub(crate) fn cancel_all(&self) {
        let _ = self.queue.clear_next();
        let mut st = lock(&self.state);
        if let Some(cancel) = st.next_cancel.take() {
            cancel.cancel();
        }
        for cancel in st.active_cancels.drain(..) {
            cancel.cancel();
        }
    }
}

/// Cancels a player's streams when dropped.
struct CancelOnDrop {
    cancels: Arc<Cancels>,
    bridge: Arc<TransitionBridge>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.cancels.cancel();
        self.bridge.cancel_all();
    }
}

struct Current {
    id: String,
    meta: TrackMeta,
    /// The rendition playing, which the supervisor or seamless transitions may change.
    live: Arc<Mutex<Live>>,
    downloaded: bool,
    /// True once the finished track's online EBU R128 measurement was saved to the cache.
    measurement_persisted: bool,
    /// Number of seamless track transitions already applied to `Current`.
    active_transitions: u64,
    /// Monotonic transition sequence offset inherited when this player opened.
    transition_base: u64,
    /// Shared monotonic transition sequence across the lifetime of `NativePlayback`.
    global_transition_seq: Arc<AtomicU64>,
    bridge: Arc<TransitionBridge>,
    /// Declared before `player` so it drops first: dropping the player joins its decode
    /// thread, which may be waiting on a stalled download or retrying a key.
    cancel: CancelOnDrop,
    player: Player,
    /// Where this player's first frame sits in the track.
    offset: Duration,
    duration: Duration,
}

impl Current {
    fn is_bit_perfect(&self) -> bool {
        lock(&self.live).renditions.request.bit_perfect
    }

    /// Stops the player and ends its decode thread's waits (see [`Cancel`]).
    fn stop(&self) {
        self.player.stop();
        self.cancel.cancels.cancel();
        self.bridge.cancel_all();
    }

    /// Records completed and full-coverage online EBU R128 readings into `cache`, rejecting
    /// seeks (`offset > 2 s`) and short skips (`< 90%` coverage) so partial snippets never
    /// poison the Sound Check cache.
    fn record_measurements(&mut self, cache: &Mutex<LoudnessCache>, finished: bool) -> bool {
        let completed = self.player.take_completed_measurements();
        let active_reading = (!self.measurement_persisted)
            .then(|| self.player.measurement())
            .flatten();
        if completed.is_empty() && active_reading.is_none() {
            return false;
        }
        let mut changed = false;
        for m in completed {
            if record_completed_if_eligible(cache, &m) {
                changed = true;
            }
        }
        if let Some(m) = active_reading {
            if !m.rate_matched()
                && record_measurement_if_eligible(
                    cache,
                    &self.id,
                    m.mix,
                    m.layout,
                    m.integrated_lufs,
                    m.peak,
                    self.offset,
                    m.measured_secs,
                    self.duration,
                    finished,
                    m.has_sound_check,
                )
            {
                changed = true;
            }
            if finished {
                self.measurement_persisted = true;
            }
        }
        changed
    }

    /// Syncs `Current` if the audio engine seamlessly crossed into a queued next track.
    fn sync_transition(&mut self, cache: &Arc<Mutex<LoudnessCache>>, saver: &Arc<CacheSaver>) {
        let seen = self.player.transition_seq();
        if seen <= self.active_transitions {
            return;
        }
        self.global_transition_seq
            .fetch_max(self.transition_base + seen, Ordering::AcqRel);
        let completed = self.player.take_completed_measurements();
        if !completed.is_empty() {
            let mut changed = false;
            for m in completed {
                if record_completed_if_eligible(cache, &m) {
                    changed = true;
                }
            }
            if changed {
                saver.save_async(cache);
            }
        }
        self.bridge.sync_live(&self.live);
        while self.active_transitions < seen {
            self.active_transitions += 1;
            let next = lock(&self.bridge.state).for_player.pop_front();
            if let Some(next) = next {
                self.id = next.id;
                self.meta = next.meta;
                self.offset = Duration::ZERO;
                self.duration = next.duration;
                self.downloaded = next.downloaded;
                self.measurement_persisted = false;
            } else if let Some(active_id) = self.player.active_track_id() {
                self.id = active_id;
                self.offset = Duration::ZERO;
                self.measurement_persisted = false;
                if let Some(dur) = self.player.active_duration() {
                    self.duration = dur;
                }
            }
        }
    }

    fn position(&self) -> Duration {
        let pos = self.offset + self.player.position();
        if self.duration.is_zero() {
            pos
        } else {
            pos.min(self.duration)
        }
    }
}

/// A track whose stream is currently opening (after `play` resolved it, a seek, or a
/// device change). Kept so `status()` shows Loading at the
/// target position rather than flashing Idle at 0, and so `pause`/`resume` or a
/// follow-up `seek` still knows the track and desired pause state.
struct Opening {
    id: String,
    meta: TrackMeta,
    renditions: Renditions,
    offset: Duration,
    quality: StreamQuality,
    duration: Duration,
    paused: bool,
}

impl Opening {
    fn status(&self, ended: bool, transition_seq: u64) -> PlayerStatus {
        PlayerStatus {
            state: match (self.paused, ended) {
                (true, _) => PlayerState::Paused,
                (false, true) => PlayerState::Ended,
                (false, false) => PlayerState::Loading,
            },
            position: if ended { self.duration } else { self.offset },
            duration: self.duration,
            disconnected_output: None,
            output: None,
            render_sample_rate: None,
            quality: Some(self.quality.clone()),
            track_id: Some(self.id.clone()),
            transition_seq,
            blend: None,
            sing_along_bypassed: false,
            failure: None,
        }
    }
}

enum PlaybackState {
    Idle,
    /// `play` is looking the track up. A seek meanwhile moves `status.position`, where
    /// the stream then opens.
    Resolving {
        status: PlayerStatus,
    },
    Opening(Opening),
    Ended(Opening),
    Active(Current),
}

impl PlaybackState {
    fn status_checked(&self, transition_seq: u64) -> Result<PlayerStatus> {
        Ok(match self {
            Self::Idle => PlayerStatus {
                transition_seq,
                ..Default::default()
            },
            Self::Resolving { status } => {
                let mut s = status.clone();
                s.transition_seq = s.transition_seq.max(transition_seq);
                s
            }
            Self::Opening(o) => o.status(false, transition_seq),
            Self::Ended(o) => o.status(true, transition_seq),
            Self::Active(c) => {
                let mut failure = None;
                let state = if c.player.is_stopped() {
                    PlayerState::Loading
                } else {
                    match c.player.state() {
                        AudioState::Starting => PlayerState::Loading,
                        AudioState::Playing => PlayerState::Playing,
                        AudioState::Paused => PlayerState::Paused,
                        AudioState::Finished => PlayerState::Ended,
                        AudioState::Failed(e) => {
                            if c.downloaded && e.contains(lyra_core::downloads::KEY_MESSAGE) {
                                return Err(Error::DownloadKey);
                            }
                            log::warn!("playback failed: {e}");
                            let live = lock(&c.live);
                            let download = live.download.as_ref().filter(|_| !c.downloaded);
                            failure = Some(failure_of(download, e));
                            PlayerState::Error
                        }
                    }
                };
                let seq = c.transition_base + c.player.transition_seq();
                c.global_transition_seq.fetch_max(seq, Ordering::AcqRel);
                let blend = matches!(state, PlayerState::Playing | PlayerState::Paused)
                    .then(|| c.player.blend())
                    .flatten()
                    .map(|b| Blend {
                        transition_seq: c.transition_base + b.transition_seq,
                        ..b
                    });
                PlayerStatus {
                    state,
                    position: if state == PlayerState::Ended {
                        c.duration
                    } else {
                        c.position()
                    },
                    duration: c.duration,
                    disconnected_output: (state == PlayerState::Paused)
                        .then(|| c.player.disconnected_output())
                        .flatten(),
                    output: None,
                    render_sample_rate: Some(c.player.render_sample_rate()),
                    quality: Some(lock(&c.live).quality.clone()),
                    track_id: Some(c.id.clone()),
                    transition_seq: seq,
                    blend,
                    sing_along_bypassed: c.player.sing_along_bypassed(),
                    failure,
                }
            }
        })
    }

    #[cfg(test)]
    fn status(&self) -> PlayerStatus {
        self.status_checked(0).unwrap_or_default()
    }

    fn set_paused(&mut self, paused: bool) {
        match self {
            Self::Idle => {}
            Self::Resolving { status } => {
                status.state = if paused {
                    PlayerState::Paused
                } else {
                    PlayerState::Loading
                };
            }
            Self::Opening(o) | Self::Ended(o) => o.paused = paused,
            Self::Active(c) if paused => c.player.pause(),
            Self::Active(c) => c.player.resume(),
        }
    }

    fn signal_stop(&self) {
        if let Self::Active(c) = self {
            c.stop();
        }
    }

    fn is_paused(&self) -> bool {
        match self {
            Self::Idle => false,
            Self::Resolving { status } => status.state == PlayerState::Paused,
            Self::Opening(o) | Self::Ended(o) => o.paused,
            Self::Active(c) => c.player.is_paused(),
        }
    }
}

/// Why the song that `download` was for stopped. The connection, if there was nothing left to play.
fn failure_of(download: Option<&Canceller>, why: String) -> Failure {
    match download {
        _ if why.starts_with("output: ") => Failure::Other(why),
        Some(download) if !download.is_complete() && download.buffered() == 0 => {
            Failure::Connection
        }
        // An upload is read without a download of its own. Its error names the network.
        None if why.contains("network: ") => Failure::Connection,
        _ => Failure::Other(why),
    }
}

/// Upcoming tracks resolved ahead of time.
#[derive(Default)]
struct Prefetched {
    /// Bumped by every prefetch and whenever the account or credentials change. A
    /// prefetch stores its tracks only if nothing bumped it after it started.
    generation: u64,
    /// The settings the newest prefetch was made with.
    request: PlaybackPref,
    /// What `request` came down to for the output. The song playing may still have been opened
    /// with other settings.
    desired: PlaybackPref,
    tracks: HashMap<(String, PlaybackPref), StreamTrack>,
    /// The track the newest prefetch said plays next.
    next: Option<String>,
    /// Metadata for `next` (`(id, meta, duration_ms)`), used for album-preserving transitions.
    next_meta: Option<(String, TrackMeta, u64)>,
    /// Its opening, downloading while the current track plays.
    head: Option<prebuffer::Head>,
}

pub(crate) struct Settings {
    pub volume: f32,
    pub equalizer: Option<Equalizer>,
    pub device: Option<String>,
    pub session: lyra_audio::BitPerfectSession,
    pub transition_mode: TransitionMode,
    pub loudness_norm: LoudnessSettings,
    pub sing_along: SingAlongSettings,
    pub end_waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            equalizer: None,
            device: None,
            session: Default::default(),
            transition_mode: TransitionMode::Gapless,
            loudness_norm: LoudnessSettings::default(),
            sing_along: SingAlongSettings::default(),
            end_waker: None,
        }
    }
}

/// Players shutting down on their own threads (see [`NativePlayback::retire`]).
#[derive(Default)]
struct Retiring {
    count: Mutex<usize>,
    done: Condvar,
}

/// A player on its way out. Dropping it records any online loudness measurement, drops
/// the player, then counts it as gone.
struct Retiree {
    current: Option<Current>,
    loudness_cache: Arc<Mutex<LoudnessCache>>,
    loudness_saver: Arc<CacheSaver>,
    retiring: Arc<Retiring>,
}

impl Drop for Retiree {
    fn drop(&mut self) {
        if let Some(mut current) = self.current.take() {
            let finished = current.player.state() == AudioState::Finished;
            let changed = current.record_measurements(&self.loudness_cache, finished);
            drop(current);
            if changed && let Err(e) = self.loudness_saver.save_sync(&self.loudness_cache) {
                log::warn!("loudness cache save failed: {e}");
            }
        }
        *lock(&self.retiring.count) -= 1;
        self.retiring.done.notify_all();
    }
}

/// A track ready to play, before its player starts.
pub(crate) struct Opened {
    pub(crate) decoder: Decoder,
    pub(crate) quality: StreamQuality,
    pub(crate) want: Want,
    pub(crate) downloaded: bool,
    pub(crate) sound_check: Option<SoundCheck>,
    pub(crate) renditions: Renditions,
    pub(crate) cancels: Arc<Cancels>,
    /// What a [`Supervisor`] needs. None when the track has one rendition.
    pub(crate) supervised: Option<(Arc<FairPlay>, Canceller, ChannelLayout)>,
}

/// Transport commands never wait on the work they replace. Each bumps `track_gen` and/or
/// `seek_gen` under the `state` lock and returns; slow catalog, FairPlay and stream work
/// runs without a lock held, and an opener whose stamp is superseded gives up instead of
/// installing a player. Only the newest opener can start a player, and only after every
/// retired one has shut down: one PipeWire stream and one decrypting thread at a time.
pub struct NativePlayback {
    account: Arc<Mutex<Option<Arc<Account>>>>,
    agent: lyra_stream::Agent,
    creds: Mutex<Credentials>,
    /// The newest web token, for a [`Resolver`] that lives as long as the music goes on.
    web_token: Arc<Mutex<Option<String>>>,
    store: Option<lyra_stream::downloads::Store>,
    offline_mode: Arc<AtomicBool>,
    state: Mutex<PlaybackState>,
    retiring: Arc<Retiring>,
    /// Incremented on `play`, `stop`, and `drm_sign_out` to cancel older track opens.
    track_gen: AtomicU64,
    /// Incremented on `play`, `seek`, `set_output_device`, `stop`, and `drm_sign_out`
    /// to skip superseded stream opens during rapid scrubbing.
    seek_gen: AtomicU64,
    /// Highest caller request sequence seen via `supersede_before`, `play_for`, or `stop_for`.
    request_seq: Arc<AtomicU64>,
    /// Highest caller request sequence accepted under `self.state`.
    applied_seq: AtomicU64,
    /// Caller request sequence of the active track (`0` for unnumbered calls).
    track_request_seq: AtomicU64,
    /// Counts what `want_paused` announces, and once more when that is carried out. With it,
    /// whether the last of it was a pause.
    wanted: Mutex<(u64, bool)>,
    /// Keeps the players silent from a pause being announced until a resume is carried out.
    hold: Arc<AtomicBool>,
    /// Notified whenever `track_gen`, `seek_gen`, or `request_seq` changes so waiters wake immediately.
    signal: Signal,
    /// Notified when `Prefetched` changes or a player stops, driving the playback monitor.
    monitor_wake: Signal,
    settings: Arc<Mutex<Settings>>,
    loudness_cache: Arc<Mutex<LoudnessCache>>,
    loudness_saver: Arc<CacheSaver>,
    transition_seq: Arc<AtomicU64>,
    resolved: Arc<Mutex<Prefetched>>,
    recent: Arc<Mutex<Recent>>,
    analyses: Arc<Analyses>,
}

impl Default for NativePlayback {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct OpenStamp {
    pub(crate) track: u64,
    pub(crate) seek: u64,
    pub(crate) request: Option<u64>,
}

impl NativePlayback {
    /// Takes Apple's next web token. It belongs to no account, so songs already looked up stay.
    pub fn renew_developer_token(&self, token: &str) {
        lock(&self.creds).developer_token = token.to_owned();
        *lock(&self.web_token) = Some(token.to_owned());
    }

    fn is_request_superseded(&self, request: Option<u64>) -> bool {
        request.is_some_and(|seq| self.request_seq.load(Ordering::Acquire) > seq)
    }

    fn is_track_superseded(&self, stamp: OpenStamp) -> bool {
        self.track_gen.load(Ordering::Acquire) != stamp.track
            || self.is_request_superseded(stamp.request)
    }

    fn is_superseded(&self, stamp: OpenStamp) -> bool {
        self.is_track_superseded(stamp) || self.seek_gen.load(Ordering::Acquire) != stamp.seek
    }

    /// Rejects a numbered request older than one already announced or applied.
    /// Call with `self.state` held.
    fn claim_request(&self, request: Option<u64>) -> bool {
        let Some(seq) = request else {
            return true;
        };
        if seq < self.request_seq.load(Ordering::Acquire)
            || seq <= self.applied_seq.load(Ordering::Acquire)
        {
            return false;
        }
        self.request_seq.fetch_max(seq, Ordering::AcqRel);
        self.applied_seq.store(seq, Ordering::Release);
        true
    }

    fn current_request(&self) -> Option<u64> {
        let seq = self.track_request_seq.load(Ordering::Acquire);
        (seq != 0).then_some(seq)
    }

    /// Whether a pause or resume is still to be carried out: not after a newer one or another song.
    /// Call with `self.state` held.
    fn claim_wanted(&self, wanted: u64) -> bool {
        let mut newest = lock(&self.wanted);
        if newest.0 != wanted {
            return false;
        }
        newest.0 += 1;
        self.hold.store(newest.1, Ordering::Release);
        true
    }

    /// Whether a play was announced that has yet to replace what is open. Call with `self.state`
    /// held.
    fn play_is_due(&self) -> bool {
        self.request_seq.load(Ordering::Acquire) > self.applied_seq.load(Ordering::Acquire)
    }

    fn notify_change(&self) {
        self.signal.notify();
        self.retiring.done.notify_all();
    }

    fn bump_track(&self, request: Option<u64>) -> OpenStamp {
        self.track_request_seq
            .store(request.unwrap_or(0), Ordering::Release);
        let stamp = OpenStamp {
            track: self.track_gen.fetch_add(1, Ordering::AcqRel) + 1,
            seek: self.seek_gen.fetch_add(1, Ordering::AcqRel) + 1,
            request,
        };
        self.notify_change();
        stamp
    }

    fn bump_seek(&self) -> u64 {
        let seek = self.seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.notify_change();
        seek
    }

    /// Finds the installed FairPlay files and starts restoring a saved session in the
    /// background. Cheap; never blocks on the network.
    pub fn new() -> Self {
        Self::new_with_offline(false)
    }

    /// Like [`Self::new`], initializing Offline Mode and leaving the keys kept for downloads
    /// in place when it is on or some of them are recent.
    pub fn new_with_offline(offline_mode: bool) -> Self {
        let store = downloads::system_store();
        let preserve = downloads::startup_preserve_key_store(store.as_ref(), offline_mode);
        let account =
            Paths::discover().map(|p| Account::new_with_options(p, offline_mode, preserve));
        if let Some(account) = &account {
            wire_eviction_hook(account, store.as_ref());
            account.restore();
            if let Some(store) = store.clone().filter(|_| !offline_mode) {
                downloads::keep_missing_keys_later(store, account.clone());
            }
        }
        Self::with_parts(account, store, offline_mode, LoudnessCache::system())
    }

    #[cfg(test)]
    fn with_account(account: Option<Arc<Account>>) -> Self {
        Self::with_parts(account, None, false, LoudnessCache::in_memory())
    }

    #[cfg(test)]
    pub(crate) fn with_store(store: lyra_stream::downloads::Store) -> Self {
        Self::with_parts(None, Some(store), false, LoudnessCache::in_memory())
    }

    fn with_parts(
        account: Option<Arc<Account>>,
        store: Option<lyra_stream::downloads::Store>,
        offline_mode: bool,
        cache: LoudnessCache,
    ) -> Self {
        let playback = Self {
            account: Arc::new(Mutex::new(account)),
            agent: lyra_stream::agent(),
            creds: Mutex::default(),
            web_token: Arc::default(),
            store,
            offline_mode: Arc::new(AtomicBool::new(offline_mode)),
            state: Mutex::new(PlaybackState::Idle),
            retiring: Arc::default(),
            track_gen: AtomicU64::new(0),
            seek_gen: AtomicU64::new(0),
            request_seq: Arc::default(),
            applied_seq: AtomicU64::new(0),
            track_request_seq: AtomicU64::new(0),
            wanted: Mutex::default(),
            hold: Arc::default(),
            signal: Signal::default(),
            monitor_wake: Signal::default(),
            settings: Arc::default(),
            loudness_cache: Arc::new(Mutex::new(cache)),
            loudness_saver: Arc::default(),
            transition_seq: Arc::new(AtomicU64::new(0)),
            resolved: Arc::default(),
            analyses: Arc::default(),
            recent: Arc::default(),
        };
        // Migration may leave the loaded cache dirty before any track plays.
        playback.loudness_saver.save_async(&playback.loudness_cache);
        playback
    }

    fn account_opt(&self) -> Option<Arc<Account>> {
        discover_account(&self.account, self.offline_mode())
    }

    fn account(&self) -> Result<Arc<Account>> {
        installed(self.account_opt())
    }

    fn tokens(&self) -> Result<(String, String, String)> {
        tokens(lock(&self.creds).clone(), &self.account)
    }

    /// A catalog lookup that can run off the caller's thread.
    pub(crate) fn resolver(&self) -> Resolver {
        Resolver {
            agent: self.agent.clone(),
            creds: lock(&self.creds).clone(),
            web_token: self.web_token.clone(),
            generation: lock(&self.recent).generation,
            recent: self.recent.clone(),
            account: self.account.clone(),
            resolved: self.resolved.clone(),
            analyses: self.analyses.clone(),
            monitor_wake: self.monitor_wake.clone(),
            store: self.store.clone(),
            offline_mode: self.offline_mode.clone(),
        }
    }

    /// Wake the UI to check status when output drains, fails or disconnects.
    pub fn set_end_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        lock(&self.settings).end_waker = Some(Arc::new(wake));
    }

    /// Wake the UI to check lossless status when Apple no longer accepts the saved session.
    pub fn set_session_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        if let Some(account) = lock(&self.account).as_ref() {
            account.set_on_session_expired(wake);
        }
    }

    fn output_with_loudness(
        &self,
        loudness: Option<Loudness>,
        loudness_match: Option<LoudnessMatch>,
        start_offset: Duration,
        bit_perfect: bool,
    ) -> Output {
        let mut s = lock(&self.settings);
        if !bit_perfect {
            // This one follows the system default, so bit-perfect sound starts from there again.
            s.session = Default::default();
        }
        Output {
            target: s.device.clone(),
            session: s.session.clone(),
            bit_perfect,
            volume: s.volume,
            equalizer: s.equalizer,
            loudness_norm: s.loudness_norm,
            loudness,
            loudness_match,
            sing_along: s.sing_along,
            start_offset,
            ..Output::default()
        }
    }

    /// Hands the player in `old`, if any, to its own thread to shut down: dropping a player
    /// joins its decode thread, which may be inside FairPlay or waiting on a stalled
    /// download. Call with the `state` lock held, so a starting player cannot miss it.
    fn retire(&self, old: PlaybackState) {
        let PlaybackState::Active(current) = old else {
            return;
        };
        current.stop();
        *lock(&self.retiring.count) += 1;
        let retiree = Retiree {
            current: Some(current),
            loudness_cache: self.loudness_cache.clone(),
            loudness_saver: self.loudness_saver.clone(),
            retiring: self.retiring.clone(),
        };
        // If no thread can start, the closure and the player drop here instead.
        let _ = thread::Builder::new()
            .name("lyra-player-retire".into())
            .spawn(move || drop(retiree));
    }

    /// Opens `renditions` at `start` and replaces whatever was playing. When `play`
    /// resolved the track, the start and seek generation come from the `Resolving` state
    /// instead, so a seek made meanwhile is honoured.
    fn open(
        &self,
        id: &str,
        meta: TrackMeta,
        renditions: Renditions,
        start: Duration,
        stamp: OpenStamp,
        replay: Option<Resolver>,
    ) -> Result<StreamQuality> {
        let duration = Duration::from_millis(renditions.track.duration_ms());
        let estimated = track_quality(&renditions.track);
        let mut state = lock(&self.state);
        let (start, stamp) = match &*state {
            PlaybackState::Resolving { status }
                if !self.is_request_superseded(stamp.request)
                    && self.track_gen.load(Ordering::Acquire) == stamp.track =>
            {
                let seek = self.seek_gen.load(Ordering::Acquire);
                (status.position, OpenStamp { seek, ..stamp })
            }
            // A newer play, stop, seek or device change owns the state.
            _ if self.is_superseded(stamp) => return Ok(estimated),
            _ => (start, stamp),
        };
        let at_end = renditions.track.is_at_end(start.as_secs_f64());
        let opening = Opening {
            id: id.to_owned(),
            meta: meta.clone(),
            renditions: renditions.clone(),
            offset: start.min(duration),
            quality: estimated.clone(),
            duration,
            paused: state.is_paused(),
        };
        // Move into Opening and retire any old player before opening the next stream:
        // one PipeWire stream and one decrypting thread at a time.
        let old = std::mem::replace(
            &mut *state,
            if at_end {
                PlaybackState::Ended(opening)
            } else {
                PlaybackState::Opening(opening)
            },
        );
        self.retire(old);
        drop(state);

        if at_end {
            return Ok(estimated);
        }
        let superseded = || self.is_superseded(stamp);
        let Some((renditions, replay)) = self.settle(id, renditions, replay, superseded) else {
            return Ok(estimated);
        };
        let duration = Duration::from_millis(renditions.track.duration_ms());
        let query_devices = || lyra_audio::output_devices_cached(DEVICE_CACHE_TTL).ok();
        let needs_devices = lock(&self.settings).device.is_some()
            || renditions.track.codec().is_some_and(Codec::is_dolby);
        let mut device_check = DeviceCheck::start(needs_devices, Some(&self.signal), query_devices);
        let mut devices: Option<CheckedDevices> = None;
        let replay_generation = replay.as_ref().map(|r| r.generation);
        let opened = if renditions.track.is_library_file() {
            self.open_library_file(id, renditions, start, stamp, replay)
        } else {
            self.open_stream(
                id,
                renditions,
                start,
                stamp,
                replay,
                &mut device_check,
                &mut devices,
            )
        };
        let Opened {
            mut decoder,
            quality,
            want,
            downloaded,
            sound_check,
            renditions,
            cancels,
            supervised,
        } = match opened {
            None => return Ok(estimated),
            Some(Ok(opened)) => opened,
            Some(Err(e)) => {
                self.clear_opening(stamp);
                return Err(e);
            }
        };
        decoder.set_sound_check(sound_check.is_some());
        let mix = decoder.format().mix();
        let layout = decoder.layout();
        let known_loudness =
            resolve_known_loudness(&self.loudness_cache, id, mix, layout, sound_check);
        let loudness_match = resolve_loudness_match(&self.loudness_cache, id, mix, layout);
        decoder.set_loudness_match(loudness_match);
        // Start only once every retired player is gone. New players retire only under the
        // state lock, so none can start retiring while this one starts.
        let (mut state, output) = loop {
            let state = lock(&self.state);
            if superseded() {
                return Ok(quality);
            }
            let retiring = lock(&self.retiring.count);
            if *retiring != 0 {
                drop(state);
                drop(self.retiring.done.wait_timeout(retiring, POLL));
                continue;
            }
            drop(retiring);
            let mut output = self.output_with_loudness(
                known_loudness,
                loudness_match,
                start,
                renditions.request.bit_perfect,
            );
            if let Some(seq) = stamp.request {
                output.request =
                    lyra_audio::Request::new(self.request_seq.clone(), seq, self.hold.clone());
            }
            if output.target.is_some() || decoder.format().channels > 2 || devices.is_some() {
                // Settings can change during startup, including default → selected.
                // Never wait for PipeWire under the transport lock.
                let Some(checked) = &devices else {
                    drop(state);
                    let check = device_check
                        .take()
                        .unwrap_or_else(|| DeviceCheck::spawn(Some(&self.signal), query_devices));
                    devices = Some(check.wait(superseded));
                    continue;
                };
                checked.apply(&mut output);
            }
            break (state, output);
        };
        // A token change can happen while the cached stream or decoder is opening.
        if replay_generation.is_some_and(|generation| lock(&self.recent).generation != generation) {
            *state = PlaybackState::Idle;
            return Err(Error::Unauthorized);
        }
        let handoff = decoder.handoff();
        let wake = lock(&self.settings).end_waker.clone();
        let monitor_wake = self.monitor_wake.clone();
        let player = match Player::open_track_notifying(
            Some(id.to_owned()),
            (!duration.is_zero()).then_some(duration),
            decoder,
            output,
            state.is_paused(),
            move || {
                monitor_wake.notify();
                if let Some(wake) = &wake {
                    wake();
                }
            },
        ) {
            Ok(p) => p,
            Err(e) => {
                *state = PlaybackState::Idle;
                return Err(audio_err(e));
            }
        };
        let bridge = Arc::new(TransitionBridge::new(player.queue_handle()));
        let live = Arc::new(Mutex::new(Live {
            want,
            quality: quality.clone(),
            renditions,
            download: supervised.as_ref().map(|(_, download, _)| download.clone()),
        }));
        let (fairplay, supervisor) = match supervised {
            Some((fp, download, layout)) => (
                Some(fp),
                Some(Supervisor::new(start, duration, download, layout)),
            ),
            None => (None, None),
        };
        adapt::spawn_monitor(
            Prebuffer {
                resolver: self.resolver(),
                fairplay,
                live: live.clone(),
                decoded: handoff,
                cancels: cancels.clone(),
                remaining: duration.saturating_sub(start),
                offset: start,
                duration,
                current_meta: meta.clone(),
                settings: self.settings.clone(),
                loudness_cache: self.loudness_cache.clone(),
                loudness_saver: self.loudness_saver.clone(),
                bridge: Some(bridge.clone()),
            },
            supervisor,
        );
        let transition_base = self.transition_seq.load(Ordering::Acquire);
        let current = Current {
            id: id.to_owned(),
            meta,
            live,
            downloaded,
            measurement_persisted: false,
            active_transitions: 0,
            transition_base,
            global_transition_seq: self.transition_seq.clone(),
            bridge: bridge.clone(),
            cancel: CancelOnDrop { cancels, bridge },
            player,
            offset: start,
            duration,
        };
        if superseded() {
            self.retire(PlaybackState::Active(current));
            *state = PlaybackState::Idle;
        } else {
            *state = PlaybackState::Active(current);
        }
        Ok(quality)
    }

    /// Opens an encrypted Apple Music stream at `start`. None once superseded.
    #[allow(clippy::too_many_arguments)]
    fn open_stream(
        &self,
        id: &str,
        renditions: Renditions,
        start: Duration,
        stamp: OpenStamp,
        replay: Option<Resolver>,
        device_check: &mut Option<DeviceCheck>,
        devices: &mut Option<CheckedDevices>,
    ) -> Option<Result<Opened>> {
        let superseded = || self.is_superseded(stamp);
        if let Err(e) = downloads::verify_offline_download_lease(
            self.store.as_ref(),
            &renditions.track,
            self.offline_mode(),
        ) {
            return Some(Err(e));
        }
        if let Some(account) = self.account_opt()
            && let Some(e) = expired_error(&account.status(), &renditions.track)
        {
            return Some(Err(e));
        }
        let fairplay = match self
            .account()
            .and_then(|a| a.wait_fairplay(RESTORE_WAIT, superseded))
        {
            Ok(Some(fp)) => fp,
            Ok(None) => return None,
            Err(Error::Unauthorized) if renditions.track.is_downloaded() => {
                return Some(Err(stream_err(lyra_stream::Error::DownloadKey)));
            }
            Err(e) => return Some(Err(playback_open_error(e))),
        };
        let start_secs = start.as_secs_f64();
        // A fresh resolution must never reuse the rejected prebuffer.
        let mut head = start
            .is_zero()
            .then(|| prebuffer::take_head(&self.resolved, id, renditions.desired))
            .flatten();
        let mut warmup_cancel = None;
        let request = renditions.request;
        let attempt = |mut renditions: Renditions| {
            let (agent, decryptor) = (self.agent.clone(), fairplay.decryptor());
            // Dropping this cancels key warm-ups even on a rejected first attempt.
            let cancel = Cancel::keys(decryptor.canceller());
            let inline = head.as_ref().is_some_and(prebuffer::Head::init_ready);
            let head = head.take();
            let run = move || {
                let (want, track, renditions, dl, warmup) = match head {
                    Some(h) => {
                        let renditions = h.renditions.for_request(request);
                        (h.want, h.track, renditions, Some(h.download), h.warmup)
                    }
                    None => {
                        let (want, track) =
                            renditions.pick_start(&agent, Meter::global().estimate());
                        (want, track, renditions, None, None)
                    }
                };
                AudioStream::open_with(&agent, &track, decryptor, start_secs, dl)
                    .map(|stream| (want, track, renditions, stream, warmup))
            };
            // Fast path: when a prebuffered head already has its init section in memory,
            // open the stream inline without spawning a worker thread.
            let opened = if inline {
                Ok(run())
            } else {
                off_thread(
                    "lyra-stream-open",
                    Some(&self.signal),
                    superseded,
                    move |_| run(),
                )?
            };
            Some(
                opened
                    .map_err(|e| lyra_stream::Error::Io(std::io::Error::other(e)))
                    .and_then(|r| r)
                    .map(|(want, track, renditions, stream, warmup)| {
                        warmup_cancel = warmup;
                        ((want, track, renditions, stream), cancel)
                    }),
            )
        };
        let opened = open_with_refresh(
            id,
            renditions,
            replay,
            Some(&self.signal),
            superseded,
            Resolver::lookup_pref,
            attempt,
        )?;
        let ((want, track, renditions, stream), mut cancel) = match opened {
            Ok(opened) => opened,
            Err(e) => return Some(Err(e)),
        };
        let downloaded = track.is_downloaded();
        let layout = if stream.codec().is_dolby() || renditions.want.is_dolby() {
            let checked = devices.get_or_insert_with(|| {
                let check = device_check.take().unwrap_or_else(|| {
                    DeviceCheck::spawn(Some(&self.signal), || {
                        lyra_audio::output_devices_cached(DEVICE_CACHE_TTL).ok()
                    })
                });
                check.wait(superseded)
            });
            let target = lock(&self.settings).device.clone();
            checked.atmos_layout(target.as_deref(), renditions.desired.spatial)
        } else {
            ChannelLayout::Stereo
        };
        let quality = stream_quality(&track, &stream, layout);
        let sound_check = stream.init().sound_check;
        let download = stream.canceller();
        cancel.download = Some(download.downgrade());
        if superseded() {
            return None;
        }
        let decoder = match Decoder::apple_with_layout(stream, layout) {
            Ok(d) => d,
            Err(e) => return Some(Err(audio_err(e))),
        };
        let cancels = Cancels::with_wake(self.monitor_wake.clone());
        cancels.add(cancel);
        if let Some(warmup) = warmup_cancel {
            cancels.add(warmup);
        }
        if downloaded && !self.offline_mode() {
            downloads::refresh_download_lease_async(
                self.store.clone(),
                fairplay.clone(),
                track.clone(),
            );
        }
        Some(Ok(Opened {
            decoder,
            quality,
            want,
            downloaded,
            sound_check,
            renditions,
            cancels,
            supervised: Some((fairplay, download, layout)),
        }))
    }

    /// Opens a library song Apple serves as a plain file: no FairPlay, one rendition, and
    /// nothing for a [`Supervisor`] to switch. Pinned uploads open directly from disk with
    /// zero network calls or credentials. None once superseded.
    pub(crate) fn open_library_file(
        &self,
        id: &str,
        renditions: Renditions,
        start: Duration,
        stamp: OpenStamp,
        replay: Option<Resolver>,
    ) -> Option<Result<Opened>> {
        let superseded = || self.is_superseded(stamp);
        let downloaded = renditions.track.is_downloaded();
        let cancels = Cancels::with_wake(self.monitor_wake.clone());
        let (decoder, renditions) = if downloaded {
            match off_thread(
                "lyra-library-open",
                Some(&self.signal),
                superseded,
                move |_| {
                    let decoder = downloads::open_pinned_library_decoder(&renditions.track, start)
                        .unwrap_or_else(|| {
                            Err(Error::Engine("invalid pinned library file path".into()))
                        })?;
                    Ok::<_, Error>((decoder, renditions))
                },
            )?
            .map_err(Error::Engine)
            .and_then(|r| r)
            {
                Ok(opened) => opened,
                Err(e) => return Some(Err(e)),
            }
        } else {
            // The reader handles rejected URLs during both probing and playback.
            // Retrying the entire open here would refresh a rejected URL twice.
            let resolver = replay.unwrap_or_else(|| self.resolver());
            let reader_cancels = cancels.clone();
            match off_thread(
                "lyra-library-open",
                Some(&self.signal),
                superseded,
                move |abandoned| {
                    let abandoned = abandoned.clone();
                    let reader = resolver.library_reader(
                        &renditions.track,
                        renditions.desired,
                        move || abandoned.load(Ordering::Acquire) || reader_cancels.is_stopped(),
                    )?;
                    let decoder = Decoder::library(reader, start).map_err(library_open_error)?;
                    Ok((decoder, renditions))
                },
            )?
            .map_err(Error::Engine)
            .and_then(|r| r.map_err(stream_err))
            {
                Ok(opened) => opened,
                Err(e) => return Some(Err(e)),
            }
        };
        let format = decoder.format();
        log::info!(
            "library file {id}: {} at {} Hz{}",
            format.codec,
            format.rate,
            if downloaded {
                " (offline download)"
            } else {
                ""
            }
        );
        Some(Ok(Opened {
            quality: StreamQuality {
                codec: format.codec.into(),
                sample_rate: Some(format.rate),
                bit_depth: decoder.alac_bit_depth(),
                bitrate_kbps: None,
                channels: Some(format.channels),
                spatial: false,
            },
            decoder,
            want: renditions.want,
            downloaded,
            sound_check: None,
            renditions,
            cancels,
            supervised: None,
        }))
    }

    fn clear_opening(&self, stamp: OpenStamp) {
        let mut state = lock(&self.state);
        if !self.is_superseded(stamp) && matches!(*state, PlaybackState::Opening(_)) {
            *state = PlaybackState::Idle;
        }
    }

    /// Reopens the current track at `at` for seek generation `seek`, keeping its pause
    /// state (seek, device change). Takes the `state` lock the caller bumped `seek` under,
    /// so the track and the stamp match.
    fn reopen(&self, state: MutexGuard<'_, PlaybackState>, at: Duration, seek: u64) -> Result<()> {
        let stamp = OpenStamp {
            track: self.track_gen.load(Ordering::Acquire),
            seek,
            request: self.current_request(),
        };
        let (id, meta, renditions) = match &*state {
            PlaybackState::Active(c) => (
                c.id.clone(),
                c.meta.clone(),
                lock(&c.live).renditions.clone(),
            ),
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => {
                (o.id.clone(), o.meta.clone(), o.renditions.clone())
            }
            PlaybackState::Idle | PlaybackState::Resolving { .. } => {
                return Err(Error::Engine("nothing is playing".into()));
            }
        };
        drop(state);
        let gone = renditions.track.is_downloaded()
            && self
                .store
                .as_ref()
                .is_some_and(|store| !store.still_has(&id, &renditions.track));
        let (renditions, replay) = if gone {
            // The download was removed or replaced since the song started.
            let superseded = || self.is_superseded(stamp);
            match self.find(&id, renditions.desired, superseded, Resolver::lookup_pref) {
                None => return Ok(()),
                Some(Err(e)) => {
                    let mut state = lock(&self.state);
                    if !self.is_superseded(stamp) {
                        self.retire(std::mem::replace(&mut *state, PlaybackState::Idle));
                    }
                    return Err(e);
                }
                Some(Ok((mut track, replay))) => {
                    if track.is_library_file() {
                        track.song.duration_ms = renditions.track.song.duration_ms;
                    }
                    let desired = renditions.desired;
                    let want = track_want(&track, desired);
                    let found = Renditions::new(desired, want, track);
                    (found.for_request(renditions.request), replay)
                }
            }
        } else {
            // The address may have expired since the song started.
            let streamed = !renditions.track.is_downloaded() && !self.offline_mode();
            (renditions, streamed.then(|| self.resolver()))
        };
        self.open(&id, meta, renditions, at, stamp, replay)
            .map(|_| ())
    }
}

/// Everything a catalog lookup needs, owned so it can run on its own thread.
#[derive(Clone)]
pub(crate) struct Resolver {
    pub(crate) agent: lyra_stream::Agent,
    creds: Credentials,
    web_token: Arc<Mutex<Option<String>>>,
    pub(crate) account: Arc<Mutex<Option<Arc<Account>>>>,
    pub(crate) resolved: Arc<Mutex<Prefetched>>,
    recent: Arc<Mutex<Recent>>,
    analyses: Arc<Analyses>,
    monitor_wake: Signal,
    store: Option<lyra_stream::downloads::Store>,
    offline_mode: Arc<AtomicBool>,
    generation: u64,
}

impl Resolver {
    fn creds(&self) -> Credentials {
        let mut creds = self.creds.clone();
        if let Some(token) = lock(&self.web_token).clone() {
            creds.developer_token = token;
        }
        creds
    }

    /// Apple's analysis of a catalog song. Loads in the background, so ask again while it does.
    pub(crate) fn analysis(&self, id: &str) -> Lookup {
        let in_catalog = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
        if !in_catalog || self.offline_mode.load(Ordering::Acquire) {
            return Lookup::Missing;
        }
        let (agent, creds) = (self.agent.clone(), self.creds());
        let (account, id_) = (self.account.clone(), id.to_owned());
        self.analyses
            .get_with_wake(id, Some(self.monitor_wake.clone()), move || {
                let (dev, user, storefront) = tokens(creds, &account).map_err(|e| e.to_string())?;
                lyra_stream::catalog::analysis(&agent, &dev, &user, &storefront, &id_)
                    .map_err(|e| e.to_string())
            })
    }

    pub(crate) fn recent(&self) -> Result<MutexGuard<'_, Recent>> {
        let cache = lock(&self.recent);
        if cache.generation != self.generation {
            return Err(Error::Unauthorized);
        }
        Ok(cache)
    }

    /// Fast-path lookup checking pinned downloads, prefetched tracks, and recent cache
    /// without hitting the network or spawning a thread.
    pub(crate) fn resolve_cached(
        &self,
        id: &str,
        pref: PlaybackPref,
    ) -> Result<Option<(StreamTrack, bool)>> {
        let offline = self.offline_mode.load(Ordering::Acquire);
        if let Some(track) = downloads::pinned_track_in(self.store.as_ref(), id, pref, offline)? {
            return Ok(Some((track, false)));
        }
        if offline {
            return Err(Error::Engine(downloads::OFFLINE_UNPINNED_MESSAGE.into()));
        }
        let key = (id.to_owned(), pref);
        let mut recent = self.recent()?;
        let prefetched = lock(&self.resolved).tracks.remove(&key);
        // A download found ahead of time that is not one any more was removed since.
        if let Some(track) = prefetched.filter(|track| !track.is_downloaded()) {
            recent.insert(key, &track, SystemTime::now());
            return Ok(Some((track, true)));
        }
        if let Some(track) = recent.get(&key, SystemTime::now()) {
            return Ok(Some((track, true)));
        }
        Ok(None)
    }

    /// Pinned tracks take precedence. Only a reused URL merits a fresh lookup on rejection.
    #[cfg(test)]
    fn resolve(
        &self,
        id: &str,
        pref: PlaybackPref,
        lookup: impl FnOnce() -> Result<StreamTrack>,
    ) -> Result<(StreamTrack, bool)> {
        if let Some(hit) = self.resolve_cached(id, pref)? {
            return Ok(hit);
        }
        let track = lookup()?;
        self.recent()?
            .insert((id.to_owned(), pref), &track, SystemTime::now());
        Ok((track, false))
    }

    fn library_reader(
        self,
        track: &StreamTrack,
        pref: PlaybackPref,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> lyra_stream::Result<LibraryReader> {
        LibraryReader::open_with_refresh(self.agent.clone(), track, cancelled, move |agent, id| {
            let unauthorized = |_| lyra_stream::Error::Status(401);
            self.recent()
                .map_err(unauthorized)?
                .remove(&(id.to_owned(), pref));
            let (dev, user, _) = tokens(self.creds(), &self.account).map_err(unauthorized)?;
            let url = lyra_stream::library::lookup_url(agent, &dev, &user, id)?;
            drop(self.recent().map_err(unauthorized)?);
            Ok(url)
        })
    }

    /// Resolves `id` with single-pass preference fallback (Atmos → Lossless → AAC).
    fn lookup_pref(
        &self,
        id: &str,
        pref: PlaybackPref,
        abandoned: &AtomicBool,
    ) -> Result<StreamTrack> {
        let (dev, mut_, storefront) = tokens(self.creds(), &self.account)?;
        let wants = wants_for(pref);
        resolve_track_fallbacks(
            &self.agent,
            &dev,
            &mut_,
            &storefront,
            id,
            &wants,
            |song_id| {
                discover_account(&self.account, self.offline_mode.load(Ordering::Acquire))?
                    .wait_fairplay(RESTORE_WAIT, || abandoned.load(Ordering::Acquire))
                    .ok()??
                    .hls_url(song_id)
            },
        )
        .map_err(|e| {
            let status = lock(&self.account).as_ref().map(|account| account.status());
            lookup_error(&status.unwrap_or_default(), id, e)
        })
    }
}

/// Tries every [`Want`] in `wants_for(pref)` in order until one succeeds.
/// Auth failures, missing catalog songs, library uploads, and cancellations stop immediately.
#[cfg(test)]
fn lookup_with_fallback(
    id: &str,
    pref: PlaybackPref,
    abandoned: &AtomicBool,
    mut lookup: impl FnMut(Want) -> Result<StreamTrack>,
) -> Result<StreamTrack> {
    let wants = wants_for(pref);
    let mut last_err = None;
    for (idx, &want) in wants.iter().enumerate() {
        match lookup(want) {
            Ok(track) => return Ok(track),
            Err(e)
                if idx + 1 < wants.len()
                    && !lyra_stream::library::is_library_id(id)
                    && !matches!(e, Error::Unauthorized | Error::SongUnavailable)
                    && !abandoned.load(Ordering::Acquire) =>
            {
                log::info!("{want:?} unavailable for {id} ({e}); trying fallback");
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Engine("no supported stream rendition".into())))
}

fn resolve_track_fallbacks(
    agent: &lyra_stream::Agent,
    dev: &str,
    mut_: &str,
    storefront: &str,
    id: &str,
    wants: &[Want],
    device_hls: impl FnOnce(&str) -> Option<String>,
) -> Result<StreamTrack> {
    StreamTrack::resolve_with_fallbacks(agent, dev, mut_, storefront, id, wants, device_hls)
        .map(|(track, _)| track)
        .map_err(stream_err)
}

/// Replace an expired or rejected cached URL, once, with a new catalog and playlist lookup.
/// Keep the same transport stamp throughout so a newer play or seek always wins.
fn open_with_refresh<T>(
    id: &str,
    renditions: Renditions,
    replay: Option<Resolver>,
    signal: Option<&Signal>,
    superseded: impl Fn() -> bool,
    lookup: impl FnOnce(&Resolver, &str, PlaybackPref, &AtomicBool) -> Result<StreamTrack>
    + Send
    + 'static,
    mut open: impl FnMut(Renditions) -> Option<lyra_stream::Result<T>>,
) -> Option<Result<T>> {
    let (request, desired) = (renditions.request, renditions.desired);
    let expired = renditions.track.is_expired();
    let resolver = match replay {
        // Its opening may still be cached, so the stream would start and then die.
        Some(resolver) if expired => resolver,
        replay => match (replay, open(renditions)?) {
            (Some(resolver), Err(e)) if e.is_url_rejected() => resolver,
            (_, result) => return Some(result.map_err(stream_err)),
        },
    };
    log::debug!("refreshing the expired address of {id}");
    let key = (id.to_owned(), desired);
    match resolver.recent() {
        Ok(mut cache) => cache.remove(&key),
        Err(e) => return Some(Err(e)),
    }
    if superseded() {
        return None;
    }
    let refreshed = off_thread("lyra-resolve", signal, &superseded, move |abandoned| {
        let track = lookup(&resolver, &key.0, desired, abandoned)?;
        drop(resolver.recent()?);
        Ok((resolver, key, track))
    })?;
    let (resolver, key, track) = match refreshed.map_err(Error::Engine).and_then(|r| r) {
        Ok(out) => out,
        Err(e) => return Some(Err(e)),
    };
    if superseded() {
        return None;
    }
    let resolved_want = track_want(&track, desired);
    let fresh = Renditions::new(desired, resolved_want, track.clone()).for_request(request);
    let result = open(fresh)?.map_err(stream_err);
    if result.is_ok()
        && let Ok(mut cache) = resolver.recent()
    {
        cache.insert(key, &track, SystemTime::now());
    }
    Some(result)
}

fn wire_eviction_hook(account: &Account, store: Option<&lyra_stream::downloads::Store>) {
    if let Some(store) = store.cloned() {
        account.set_on_key_store_evicted(move || {
            if let Err(e) = store.clear_drm_leases() {
                log::warn!("failed to clear leases.json after FairPlay key store eviction: {e}");
            }
        });
    }
}

fn discover_account(
    slot: &Mutex<Option<Arc<Account>>>,
    offline_mode: bool,
) -> Option<Arc<Account>> {
    let mut slot = lock(slot);
    if slot.is_none()
        && let Some(paths) = Paths::discover()
    {
        let store = downloads::system_store();
        let preserve = downloads::startup_preserve_key_store(store.as_ref(), offline_mode);
        let account = Account::new_with_options(paths, offline_mode, preserve);
        wire_eviction_hook(&account, store.as_ref());
        account.restore();
        *slot = Some(account);
    }
    slot.clone()
}

fn installed(account: Option<Arc<Account>>) -> Result<Arc<Account>> {
    account.ok_or_else(|| {
        Error::Engine("Lirel's FairPlay files are not installed; reinstall Lirel".into())
    })
}

/// Developer token, media-user token and two-letter storefront for catalog calls.
fn tokens(
    creds: Credentials,
    account: &Mutex<Option<Arc<Account>>>,
) -> Result<(String, String, String)> {
    let mut media_user_token = creds.media_user_token;
    if media_user_token.is_empty() {
        media_user_token = installed(discover_account(account, false))?
            .account()
            .map(|a| a.media_user_token)
            .map_err(|_| Error::Unauthorized)?;
    }
    if creds.developer_token.is_empty() {
        return Err(Error::Unauthorized);
    }
    let storefront = if creds.storefront.is_empty() {
        "us".to_owned()
    } else {
        creds.storefront
    };
    Ok((creds.developer_token, media_user_token, storefront))
}

/// `None` = running, `Some(Some(v))` = finished, `Some(None)` = panicked.
type JobSlot<T> = Arc<Mutex<Option<Option<T>>>>;

struct JobGuard<T>(JobSlot<T>, Signal);

impl<T> Drop for JobGuard<T> {
    fn drop(&mut self) {
        lock(&self.0).get_or_insert(None);
        self.1.notify();
    }
}

/// A worker thread whose caller can abandon waiting immediately on superseding. When given
/// `NativePlayback`'s [`Signal`], waits with zero polling wakeups and wakes at once on
/// completion or cancellation.
struct AsyncJob<T> {
    name: &'static str,
    slot: JobSlot<T>,
    abandoned: Arc<AtomicBool>,
    wake: Signal,
    timeout: Option<Duration>,
}

impl<T: Send + 'static> AsyncJob<T> {
    fn spawn(
        name: &'static str,
        signal: Option<&Signal>,
        job: impl FnOnce(&Arc<AtomicBool>) -> T + Send + 'static,
    ) -> std::result::Result<Self, String> {
        let (wake, timeout) = match signal {
            Some(s) => (s.clone(), None),
            None => (Signal::default(), Some(POLL)),
        };
        let slot: JobSlot<T> = Arc::default();
        let abandoned = Arc::new(AtomicBool::new(false));
        let (w_slot, w_wake, flag) = (slot.clone(), wake.clone(), abandoned.clone());
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let guard = JobGuard(w_slot, w_wake);
                *lock(&guard.0) = Some(Some(job(&flag)));
            })
            .map_err(|e| format!("{name}: {e}"))?;
        Ok(Self {
            name,
            slot,
            abandoned,
            wake,
            timeout,
        })
    }

    fn wait(self, mut superseded: impl FnMut() -> bool) -> Option<std::result::Result<T, String>> {
        loop {
            let seen = self.wake.stamp();
            if let Some(done) = lock(&self.slot).take() {
                return Some(done.ok_or_else(|| format!("{} panicked", self.name)));
            }
            if superseded() {
                self.abandoned.store(true, Ordering::Release);
                return None;
            }
            self.wake.wait_since(seen, self.timeout);
        }
    }
}

fn off_thread<T: Send + 'static>(
    name: &'static str,
    signal: Option<&Signal>,
    superseded: impl Fn() -> bool,
    job: impl FnOnce(&Arc<AtomicBool>) -> T + Send + 'static,
) -> Option<std::result::Result<T, String>> {
    match AsyncJob::spawn(name, signal, job) {
        Ok(running) => running.wait(superseded),
        Err(e) => Some(Err(e)),
    }
}

fn track_quality(track: &StreamTrack) -> StreamQuality {
    let Some(f) = track.format() else {
        return StreamQuality::default();
    };
    let binaural = track.is_binaural();
    StreamQuality {
        codec: f.codec.as_str().into(),
        sample_rate: f.sample_rate,
        bit_depth: f.bits.map(u32::from),
        bitrate_kbps: f.bitrate_kbps,
        channels: (f.codec == Codec::Aac && binaural).then_some(2),
        spatial: binaural,
    }
}

fn stream_quality(
    track: &StreamTrack,
    stream: &AudioStream<Decryptor>,
    layout: ChannelLayout,
) -> StreamQuality {
    let codec = stream.codec();
    StreamQuality {
        codec: codec.as_str().into(),
        sample_rate: Some(stream.init().sample_rate),
        bit_depth: match codec {
            Codec::Alac => Some(u32::from(stream.init().bits)),
            Codec::Aac | Codec::Atmos | Codec::DolbyAudio => None,
        },
        bitrate_kbps: track
            .format()
            .and_then(|format| format.bitrate_kbps)
            .or_else(|| {
                (codec == Codec::Atmos)
                    .then(|| lyra_stream::fmp4::ec3_bitrate_kbps(&stream.init().codec_config))
                    .flatten()
            }),
        channels: Some(match codec {
            Codec::Atmos => layout.channels(),
            // On a 7.1 output it still has its own 5.1 channels.
            Codec::DolbyAudio => layout.channels().min(stream.init().channels),
            Codec::Alac | Codec::Aac => 2,
        }),
        spatial: track.is_binaural() || (codec == Codec::Atmos && layout.is_binaural()),
    }
}

fn want_for(quality: QualityPref) -> Want {
    match quality {
        QualityPref::High => Want::Aac,
        QualityPref::Lossless => Want::Alac { hi_res: false },
        QualityPref::HiResLossless => Want::Alac { hi_res: true },
    }
}

/// Ordered rendition preference list for `pref`, from most preferred to AAC fallback.
pub(crate) fn wants_for(pref: PlaybackPref) -> Vec<Want> {
    let stereo = want_for(pref.quality);
    let mut wants = Vec::with_capacity(4);
    if pref.dolby_atmos {
        if pref.wants_apple_binaural() {
            wants.push(Want::Binaural);
        }
        wants.push(Want::Atmos);
        if !pref.skip_dolby_audio {
            wants.push(Want::DolbyAudio);
        }
    }
    wants.push(stereo);
    if stereo != Want::Aac {
        wants.push(Want::Aac);
    }
    wants
}

/// Concrete [`Want`] represented by an already-resolved track under `pref`.
pub(crate) fn track_want(track: &StreamTrack, pref: PlaybackPref) -> Want {
    match track.codec() {
        Some(Codec::Atmos) => Want::Atmos,
        Some(Codec::DolbyAudio) => Want::DolbyAudio,
        Some(Codec::Alac) => Want::Alac {
            hi_res: matches!(pref.quality, QualityPref::HiResLossless),
        },
        Some(Codec::Aac) if track.is_binaural() => Want::Binaural,
        Some(Codec::Aac) => Want::Aac,
        None => want_for(pref.quality),
    }
}

fn stream_err(e: lyra_stream::Error) -> Error {
    match e {
        lyra_stream::Error::Status(401 | 403) => Error::Unauthorized,
        lyra_stream::Error::DownloadKey => Error::DownloadKey,
        lyra_stream::Error::SongUnavailable(_) => Error::SongUnavailable,
        lyra_stream::Error::Unavailable(m) => Error::Engine(m),
        e => Error::Engine(e.to_string()),
    }
}

fn library_open_error(e: lyra_audio::Error) -> lyra_stream::Error {
    match e {
        lyra_audio::Error::Io(e) => match e.downcast::<lyra_stream::Error>() {
            Ok(error) => error,
            Err(e) => lyra_stream::Error::Io(e),
        },
        e => lyra_stream::Error::Unavailable(e.to_string()),
    }
}

fn audio_err(e: lyra_audio::Error) -> Error {
    Error::Engine(e.to_string())
}

/// Playback needs FairPlay keys even for AAC, so a library session alone cannot start a
/// stream. Say what to do instead of the generic "not signed in" error.
fn playback_open_error(e: Error) -> Error {
    match e {
        Error::Unauthorized => {
            Error::Other("Sign in with your Apple ID in Settings to play music.".into())
        }
        e => e,
    }
}

/// Why `track` cannot play once the session has expired. It would start on the key all songs
/// share and stop at its own. An `.m4p` download has its key in the file.
fn expired_error(status: &LosslessStatus, track: &StreamTrack) -> Option<Error> {
    let own_key = track.is_downloaded()
        && track.media.as_ref().is_some_and(|media| {
            media
                .key_uris
                .iter()
                .any(|key| key.starts_with(lyra_stream::hls::FILE_KEY))
        });
    (status.session_expired && !own_key).then(|| Error::Other(status.detail.clone()))
}

/// Why the lookup of song `id` failed. Without a session Apple does not name the only stream some
/// catalog songs have.
fn lookup_error(status: &LosslessStatus, id: &str, e: Error) -> Error {
    if status.session_expired && !lyra_stream::library::is_library_id(id) {
        return Error::Other(status.detail.clone());
    }
    e
}

/// Same slider law as the app's other platforms: linear 0–100 in, PipeWire's cubic curve applied by lyra-audio.
fn volume_of(volume: u8) -> f32 {
    f32::from(volume.min(100)) / 100.0
}

fn equalizer_of(eq: &EqualizerSettings) -> Option<Equalizer> {
    if !eq.enabled {
        return None;
    }
    let (bands_db, parametric) = match eq.mode {
        EqualizerMode::Graphic => (eq.bands, Default::default()),
        EqualizerMode::Parametric => ([0.0; 10], eq.parametric),
    };
    Some(Equalizer {
        preamp_db: eq.preamp,
        auto_preamp: eq.auto_preamp,
        bands_db,
        parametric,
    })
}

/// The sinks that can play. The active one is the chosen sink, or the system default when
/// none is chosen or the chosen one is unplugged or gone (playback falls back the same way).
fn map_output_devices(
    devices: Vec<lyra_audio::OutputDevice>,
    chosen: Option<&str>,
) -> Vec<AudioOutputDevice> {
    let playing_on = chosen
        .filter(|c| target_playable(c, Some(&devices)))
        .map(str::to_owned)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.is_default && d.available)
                .map(|d| d.node_name.clone())
        });
    devices
        .into_iter()
        .filter(|d| d.available)
        .map(|d| AudioOutputDevice {
            active: playing_on.as_deref() == Some(d.node_name.as_str()),
            kind: output_kind(d.kind),
            system_default: d.is_default,
            id: d.node_name,
            name: d.description,
            detail: String::new(),
        })
        .collect()
}

fn output_kind(kind: lyra_audio::DeviceKind) -> OutputKind {
    match kind {
        lyra_audio::DeviceKind::Speaker => OutputKind::Speaker,
        lyra_audio::DeviceKind::Headphones => OutputKind::Headphones,
        lyra_audio::DeviceKind::Display => OutputKind::Display,
        lyra_audio::DeviceKind::Usb => OutputKind::Usb,
        lyra_audio::DeviceKind::Bluetooth => OutputKind::Bluetooth,
    }
}

/// A single snapshot works even if the chosen sink changes while the stream opens.
/// Dropping abandons the check. Only the bounded PipeWire query remains on the worker,
/// with no player state and no blocking send.
struct DeviceCheck(Option<AsyncJob<Option<Vec<lyra_audio::OutputDevice>>>>);

/// Result of a [`DeviceCheck`]. `None` when PipeWire did not answer or the check was abandoned.
pub(crate) struct CheckedDevices(pub(crate) Option<Vec<lyra_audio::OutputDevice>>);

impl DeviceCheck {
    fn start(
        needed: bool,
        signal: Option<&Signal>,
        query: impl FnOnce() -> Option<Vec<lyra_audio::OutputDevice>> + Send + 'static,
    ) -> Option<Self> {
        needed.then(|| Self::spawn(signal, query))
    }

    fn spawn(
        signal: Option<&Signal>,
        query: impl FnOnce() -> Option<Vec<lyra_audio::OutputDevice>> + Send + 'static,
    ) -> Self {
        match AsyncJob::spawn("lyra-output-check", signal, move |_| query()) {
            Ok(job) => Self(Some(job)),
            Err(e) => {
                log::warn!("could not check audio outputs: {e}");
                Self(None)
            }
        }
    }

    fn wait(self, superseded: impl FnMut() -> bool) -> CheckedDevices {
        CheckedDevices(
            self.0
                .and_then(|job| job.wait(superseded))
                .and_then(std::result::Result::ok)
                .flatten(),
        )
    }
}

impl CheckedDevices {
    fn active_sink(&self, target: Option<&str>) -> Option<&lyra_audio::OutputDevice> {
        let devices = self.0.as_deref()?;
        target
            .and_then(|t| devices.iter().find(|d| d.node_name == t && d.available))
            .or_else(|| devices.iter().find(|d| d.is_default && d.available))
    }

    /// What `pref` asks for on the active sink.
    pub(crate) fn settle(&self, target: Option<&str>, pref: PlaybackPref) -> PlaybackPref {
        let layout = self.atmos_layout(target, pref.spatial);
        pref.for_output(layout != ChannelLayout::Stereo, layout.channels() > 2)
    }

    pub(crate) fn atmos_layout(&self, target: Option<&str>, spatial: SpatialMode) -> ChannelLayout {
        match self.active_sink(target) {
            Some(sink) => ChannelLayout::from_sink(sink.channels, sink.kind, spatial),
            None if spatial == SpatialMode::On => ChannelLayout::Binaural,
            None => ChannelLayout::Stereo,
        }
    }

    fn apply(&self, output: &mut Output) {
        if !output.bit_perfect
            && let Some(target) = &output.target
            && !target_playable(target, self.0.as_deref())
        {
            log::warn!("audio output {target} is not connected; playing on the system default");
            output.target = None;
        }
        if let Some(sink) = self.active_sink(output.target.as_deref()) {
            output.surround_rear_51 = sink.surround_rear_51;
        }
    }
}

/// Whether a stream sent to `target` can play: it exists and something is plugged into it.
/// Unknown (PipeWire did not answer) counts as playable.
fn target_playable(target: &str, devices: Option<&[lyra_audio::OutputDevice]>) -> bool {
    devices.is_none_or(|devices| devices.iter().any(|d| d.node_name == target && d.available))
}

impl NativePlayback {
    /// `play` with the catalog lookup injected. Cached hits resolve inline without spawning
    /// a thread; cold lookups run on their own thread so a newer play, stop or sign-out
    /// abandons them at once (a seek only moves the start).
    fn play_with_lookup(
        &self,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
        lookup: impl FnOnce(&Resolver, &str, PlaybackPref, &AtomicBool) -> Result<StreamTrack>
        + Send
        + 'static,
    ) -> Result<StreamQuality> {
        self.start(None, track, pref, start_ms, false, lookup)
    }

    /// `chosen` starts a new bit-perfect session.
    fn start(
        &self,
        request: Option<u64>,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
        chosen: bool,
        lookup: impl FnOnce(&Resolver, &str, PlaybackPref, &AtomicBool) -> Result<StreamTrack>
        + Send
        + 'static,
    ) -> Result<StreamQuality> {
        sound::stop_and_wait();
        let stamp = {
            let mut state = lock(&self.state);
            if !self.claim_request(request) {
                return Ok(StreamQuality::default());
            }
            let stamp = self.bump_track(request);
            // This song opens the way that was announced last, so nothing is left to carry out.
            let paused = request.is_some() && {
                let mut wanted = lock(&self.wanted);
                wanted.0 += 1;
                self.hold.store(wanted.1, Ordering::Release);
                wanted.1
            };
            if chosen {
                // Under the state lock: a song that was still opening is superseded now, and
                // cannot take the new session.
                lock(&self.settings).session = Default::default();
            }
            let old = std::mem::replace(
                &mut *state,
                PlaybackState::Resolving {
                    status: PlayerStatus {
                        state: if paused {
                            PlayerState::Paused
                        } else {
                            PlayerState::Loading
                        },
                        position: Duration::from_millis(start_ms),
                        duration: Duration::from_millis(track.duration_ms),
                        track_id: Some(track.id.clone()),
                        transition_seq: self.transition_seq.load(Ordering::Acquire),
                        ..PlayerStatus::default()
                    },
                },
            );
            self.retire(old);
            stamp
        };
        let superseded = || self.is_track_superseded(stamp);
        if superseded() {
            return Ok(StreamQuality::default());
        }
        // The session may have failed to start, for example while another Lyra had it.
        if let Some(account) = self.account_opt() {
            account.restore();
        }
        let desired = self.pref_for_output(pref, superseded);
        let (mut resolved, replay) = match self.find(&track.id, desired, superseded, lookup) {
            Some(Ok(found)) => found,
            None => return Ok(StreamQuality::default()),
            Some(Err(e)) => {
                let mut state = lock(&self.state);
                if !superseded() {
                    *state = PlaybackState::Idle;
                }
                return Err(e);
            }
        };
        if resolved.is_library_file() && track.duration_ms > 0 {
            // Only the library says how long its files are.
            resolved.song.duration_ms = track.duration_ms;
        }
        let want = track_want(&resolved, desired);
        let renditions = Renditions::new(desired, want, resolved).for_request(pref);
        self.open(
            &track.id,
            TrackMeta::from_track(track),
            renditions,
            Duration::from_millis(start_ms),
            stamp,
            replay,
        )
    }

    /// Settles "Dolby Atmos only with surround or Spatial Audio" for the output that plays now.
    pub(crate) fn pref_for_output(
        &self,
        pref: PlaybackPref,
        superseded: impl FnMut() -> bool,
    ) -> PlaybackPref {
        if !pref.needs_output() {
            return pref.for_output(true, true);
        }
        let devices = self.checked_devices(superseded);
        let target = lock(&self.settings).device.clone();
        devices.settle(target.as_deref(), pref)
    }

    /// Whether bit-perfect sound stays on another device than `wanted`, or the system default.
    fn plays_elsewhere(&self, wanted: Option<&str>) -> bool {
        let Some(on) = lock(&self.settings).session.current() else {
            return false;
        };
        if let Some(wanted) = wanted {
            return wanted != on;
        }
        lyra_audio::output_devices()
            .is_ok_and(|devices| devices.iter().any(|d| d.is_default && d.node_name != on))
    }

    fn checked_devices(&self, superseded: impl FnMut() -> bool) -> CheckedDevices {
        DeviceCheck::spawn(Some(&self.signal), || {
            lyra_audio::output_devices_cached(DEVICE_CACHE_TTL).ok()
        })
        .wait(superseded)
    }

    /// What `request` came down to for the song that is open, if it was asked for with it.
    fn pref_in_use(&self, request: PlaybackPref) -> Option<PlaybackPref> {
        let state = lock(&self.state);
        let (asked, desired) = match &*state {
            PlaybackState::Active(c) => {
                let live = lock(&c.live);
                (live.renditions.request, live.renditions.desired)
            }
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => {
                (o.renditions.request, o.renditions.desired)
            }
            PlaybackState::Idle | PlaybackState::Resolving { .. } => return None,
        };
        (asked == request).then_some(desired)
    }

    /// The track of `id` for `pref`: from the caches, or looked up on its own thread. The
    /// resolver comes with a cached one, whose address may have expired. None once superseded.
    fn find(
        &self,
        id: &str,
        pref: PlaybackPref,
        superseded: impl Fn() -> bool,
        lookup: impl FnOnce(&Resolver, &str, PlaybackPref, &AtomicBool) -> Result<StreamTrack>
        + Send
        + 'static,
    ) -> Option<Result<(StreamTrack, Option<Resolver>)>> {
        let resolver = self.resolver();
        match resolver.resolve_cached(id, pref) {
            Ok(Some((track, cached))) => return Some(Ok((track, cached.then_some(resolver)))),
            Err(e) => return Some(Err(e)),
            Ok(None) => {}
        }
        let id = id.to_owned();
        let found = off_thread(
            "lyra-resolve",
            Some(&self.signal),
            superseded,
            move |abandoned| {
                let track = lookup(&resolver, &id, pref, abandoned)?;
                resolver
                    .recent()?
                    .insert((id, pref), &track, SystemTime::now());
                Ok((track, None))
            },
        )?;
        Some(found.map_err(Error::Engine).and_then(|r| r))
    }

    /// Picks the rendition again when the output changed since the song was looked up. A song
    /// that cannot be looked up now plays as it is. None once superseded.
    fn settle(
        &self,
        id: &str,
        mut renditions: Renditions,
        replay: Option<Resolver>,
        superseded: impl Fn() -> bool,
    ) -> Option<(Renditions, Option<Resolver>)> {
        let request = renditions.request;
        if !request.needs_output() {
            return Some((renditions, replay));
        }
        let devices = self.checked_devices(&superseded);
        if superseded() {
            return None;
        }
        // Without an answer from PipeWire, stay with what was picked before.
        if devices.0.is_none() && request.spatial != SpatialMode::On {
            return Some((renditions, replay));
        }
        let target = lock(&self.settings).device.clone();
        let desired = devices.settle(target.as_deref(), request);
        if desired == renditions.desired {
            return Some((renditions, replay));
        }
        let track = &renditions.track;
        if track.is_downloaded() || !track.song.dolby() {
            renditions.desired = desired;
            return Some((renditions, replay));
        }
        match self.find(id, desired, &superseded, Resolver::lookup_pref)? {
            Ok((track, replay)) => {
                let want = track_want(&track, desired);
                let settled = Renditions::new(desired, want, track).for_request(request);
                Some((settled, replay))
            }
            Err(e) => {
                log::warn!("cannot switch {id} to a rendition for this output: {e}");
                Some((renditions, replay))
            }
        }
    }

    #[cfg(test)]
    fn play_resolving(
        &self,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
        lookup: impl Fn(&Resolver, &str, Want, &AtomicBool) -> Result<StreamTrack> + Send + 'static,
    ) -> Result<StreamQuality> {
        self.play_with_lookup(
            track,
            pref,
            start_ms,
            move |resolver, id, pref, abandoned| {
                lookup_with_fallback(id, pref, abandoned, |want| {
                    lookup(resolver, id, want, abandoned)
                })
            },
        )
    }

    /// `prefetch` with the catalog lookup injected.
    #[cfg(test)]
    fn prefetch_with(
        &self,
        upcoming: &[Track],
        pref: PlaybackPref,
        resolve: impl Fn(&str, PlaybackPref) -> Result<StreamTrack> + Send + 'static,
    ) -> Result<()> {
        let claim = self.claim_prefetch(pref, false);
        self.spawn_prefetch(claim, upcoming, pref, resolve)
    }

    /// Supersedes every earlier prefetch: only the newest one stores its tracks.
    /// `forget` also drops the next song that was found.
    fn claim_prefetch(&self, request: PlaybackPref, forget: bool) -> u64 {
        let mut cache = lock(&self.resolved);
        cache.generation += 1;
        cache.request = request;
        if forget {
            cache.next = None;
            cache.head = None;
        }
        cache.generation
    }

    /// Resolves `upcoming` on its own thread and replaces the prefetched tracks with them,
    /// unless prefetch `claim` was superseded meanwhile.
    fn spawn_prefetch(
        &self,
        claim: u64,
        upcoming: &[Track],
        pref: PlaybackPref,
        resolve: impl Fn(&str, PlaybackPref) -> Result<StreamTrack> + Send + 'static,
    ) -> Result<()> {
        let eligible: Vec<&Track> = upcoming
            .iter()
            .filter(|t| !t.id.is_empty() && !t.is_music_video)
            .take(PREFETCH_TRACKS)
            .collect();
        let ids: Vec<String> = eligible.iter().map(|t| t.id.clone()).collect();
        let next_meta = eligible
            .first()
            .map(|t| (t.id.clone(), TrackMeta::from_track(t), t.duration_ms));
        let (needs_work, next_id) = {
            let mut cache = lock(&self.resolved);
            if cache.generation != claim {
                return Ok(());
            }
            cache.desired = pref;
            cache.next = ids.first().cloned();
            cache.next_meta = next_meta;
            cache
                .tracks
                .retain(|(id, quality), _| *quality == pref && ids.contains(id));
            if cache
                .head
                .as_ref()
                .is_some_and(|h| cache.next.as_ref() != Some(&h.id) || h.desired != pref)
            {
                cache.head = None;
            }
            let needs_work = ids
                .iter()
                .any(|id| !cache.tracks.contains_key(&(id.clone(), pref)));
            (needs_work, cache.next.clone())
        };
        // If the user changed the upcoming track mid-song, drop any stale queued track on
        // the active player before waking the monitor to prepare the new one.
        {
            let state = lock(&self.state);
            if let PlaybackState::Active(c) = &*state {
                let stale = {
                    let st = lock(&c.bridge.state);
                    st.queued_id.as_ref().is_some_and(|qid| {
                        next_id.as_ref() != Some(qid)
                            || st
                                .pending_live
                                .back()
                                .is_some_and(|queued| queued.renditions.desired != pref)
                    })
                };
                if stale {
                    c.bridge.clear_pending();
                }
            }
        }
        self.monitor_wake.notify();
        if !needs_work {
            return Ok(());
        }
        let (resolved, monitor_wake) = (self.resolved.clone(), self.monitor_wake.clone());
        thread::Builder::new()
            .name("lyra-prefetch".into())
            .spawn(move || {
                for id in ids {
                    let key = (id.clone(), pref);
                    let cache = lock(&resolved);
                    if cache.generation != claim {
                        return;
                    }
                    if cache.tracks.contains_key(&key) {
                        continue;
                    }
                    drop(cache);
                    match resolve(&id, pref) {
                        Ok(t) => {
                            // A skip can consume this result while later lookups are
                            // still on the network. Never put consumed tracks back.
                            let mut cache = lock(&resolved);
                            if cache.generation != claim {
                                return;
                            }
                            cache.tracks.insert(key, t);
                            drop(cache);
                            monitor_wake.notify();
                        }
                        Err(e) => log::debug!("prefetch {id}: {e}"),
                    }
                }
            })
            .map_err(|e| Error::Engine(e.to_string()))?;
        Ok(())
    }

    /// Invalidate both caches and all lookups started under the previous credentials.
    fn forget_resolved(&self) {
        let mut recent = lock(&self.recent);
        recent.clear();
        let mut cache = lock(&self.resolved);
        cache.generation += 1;
        cache.tracks.clear();
        cache.next = None;
        cache.next_meta = None;
        cache.head = None;
    }
    fn stop_with_seq(&self, request: Option<u64>) -> Result<()> {
        let mut state = lock(&self.state);
        if !self.claim_request(request) {
            return Ok(());
        }
        self.bump_track(None);
        let old = std::mem::replace(&mut *state, PlaybackState::Idle);
        self.retire(old);
        Ok(())
    }
}

impl Playback for NativePlayback {
    fn supersede_before(&self, seq: u64) {
        if self.request_seq.fetch_max(seq, Ordering::AcqRel) < seq {
            self.notify_change();
        }
    }

    fn play(&self, track: &Track, pref: PlaybackPref, start_ms: u64) -> Result<StreamQuality> {
        self.play_with_lookup(track, pref, start_ms, Resolver::lookup_pref)
    }

    fn play_chosen(
        &self,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
    ) -> Result<StreamQuality> {
        self.start(None, track, pref, start_ms, true, Resolver::lookup_pref)
    }

    fn play_for(
        &self,
        seq: u64,
        track: &Track,
        pref: PlaybackPref,
        start_ms: u64,
        chosen: bool,
    ) -> Result<StreamQuality> {
        self.start(
            Some(seq),
            track,
            pref,
            start_ms,
            chosen,
            Resolver::lookup_pref,
        )
    }

    fn want_paused(&self, paused: bool) -> u64 {
        let mut wanted = lock(&self.wanted);
        if paused {
            self.hold.store(true, Ordering::Release);
        }
        *wanted = (wanted.0 + 1, paused);
        wanted.0
    }

    fn pause(&self) -> Result<()> {
        lock(&self.state).set_paused(true);
        Ok(())
    }

    fn pause_for(&self, wanted: u64) -> Result<()> {
        let mut state = lock(&self.state);
        if self.claim_wanted(wanted) {
            state.set_paused(true);
        }
        Ok(())
    }

    fn resume(&self) -> Result<()> {
        sound::stop_and_wait();
        lock(&self.state).set_paused(false);
        Ok(())
    }

    fn resume_for(&self, wanted: u64, chosen: bool) -> Result<()> {
        sound::stop_and_wait();
        let session = lock(&self.settings).session.clone();
        // Asked before taking the state lock.
        let gone = session.device_gone();
        let mut state = lock(&self.state);
        if self.play_is_due() || !self.claim_wanted(wanted) {
            return Ok(());
        }
        if !chosen {
            state.set_paused(false);
            return Ok(());
        }
        {
            let mut settings = lock(&self.settings);
            if !gone && !settings.session.has_ended() {
                drop(settings);
                state.set_paused(false);
                return Ok(());
            }
            // The session is over, also if its device is back by now. The user goes on, so there
            // is a new one.
            settings.session = Default::default();
        }
        let at = match &mut *state {
            PlaybackState::Active(c) if c.is_bit_perfect() => {
                c.sync_transition(&self.loudness_cache, &self.loudness_saver);
                let at = c.position();
                c.stop();
                c.player.resume();
                at
            }
            PlaybackState::Opening(o) if o.renditions.request.bit_perfect => {
                o.paused = false;
                o.offset
            }
            // What is still looked up opens in the new session.
            _ => {
                state.set_paused(false);
                return Ok(());
            }
        };
        let seek = self.bump_seek();
        self.reopen(state, at, seek)
    }

    fn stop(&self) -> Result<()> {
        self.stop_with_seq(None)
    }

    fn stop_for(&self, seq: u64) -> Result<()> {
        self.stop_with_seq(Some(seq))
    }

    fn seek(&self, position_ms: u64) -> Result<()> {
        sound::stop_and_wait();
        let at = Duration::from_millis(position_ms);
        let mut state = lock(&self.state);
        if self.play_is_due() {
            // The seek is for that play. Its caller seeks again once it opened.
            return Ok(());
        }
        if let PlaybackState::Active(c) = &mut *state {
            c.sync_transition(&self.loudness_cache, &self.loudness_saver);
            // Bit-perfect output that failed only opens again for `play`.
            if let AudioState::Failed(reason) = c.player.state()
                && c.is_bit_perfect()
            {
                return Err(Error::Engine(reason));
            }
        }
        state.signal_stop();
        let seek = self.bump_seek();
        if let PlaybackState::Resolving { status } = &mut *state {
            // `play` opens here once the track is resolved.
            status.position = at;
            return Ok(());
        }
        self.reopen(state, at, seek)
    }

    fn set_volume(&self, volume: u8) -> Result<()> {
        let volume = volume_of(volume);
        let state = lock(&self.state);
        lock(&self.settings).volume = volume;
        if let PlaybackState::Active(c) = &*state {
            c.player.set_volume(volume);
        }
        Ok(())
    }

    fn status(&self) -> Result<PlayerStatus> {
        let mut state = lock(&self.state);
        if self.play_is_due() {
            // What is still open is no longer what the caller asks about.
            return Ok(PlayerStatus::default());
        }
        let mut persist = false;
        let status = loop {
            if let PlaybackState::Active(c) = &mut *state {
                c.sync_transition(&self.loudness_cache, &self.loudness_saver);
                if !c.measurement_persisted && c.player.state() == AudioState::Finished {
                    persist |= c.record_measurements(&self.loudness_cache, true);
                }
            }
            let status = state.status_checked(self.transition_seq.load(Ordering::Acquire));
            // The output thread may have moved on to the queued song meanwhile, and failed to
            // open it. That failure must not be reported with the previous song's ID.
            let moved_on = matches!(&*state, PlaybackState::Active(c)
                if c.player.transition_seq() > c.active_transitions);
            if !moved_on {
                break status;
            }
        };
        let output = match &*state {
            PlaybackState::Active(c) if c.is_bit_perfect() => {
                lock(&self.settings).session.current()
            }
            _ => None,
        };
        drop(state);
        if persist {
            self.loudness_saver.save_async(&self.loudness_cache);
        }
        status.map(|status| PlayerStatus { output, ..status })
    }

    fn prefetch(&self, upcoming: &[Track], pref: PlaybackPref) -> Result<()> {
        // The next song follows the open one, so it is found for the same output. Without one to
        // follow, nothing found for other settings may play while PipeWire is asked.
        let in_use = self.pref_in_use(pref);
        let ask = in_use.is_none() && pref.needs_output();
        // Claim before reading the tokens, so changing them later supersedes this prefetch.
        let claim = self.claim_prefetch(pref, ask);
        if ask && let PlaybackState::Active(c) = &*lock(&self.state) {
            c.bridge.clear_pending();
        }
        let pref = in_use.unwrap_or_else(|| {
            self.pref_for_output(pref, || lock(&self.resolved).generation != claim)
        });
        let offline = self.offline_mode();
        let creds = (!offline).then(|| self.tokens().ok()).flatten();
        let store = self.store.clone();
        if creds.is_none() && store.is_none() {
            return Ok(());
        }
        let agent = self.agent.clone();
        let account = self.account_opt();
        let wants = wants_for(pref);
        self.spawn_prefetch(claim, upcoming, pref, move |id, _| {
            if let Some(track) = downloads::pinned_track_in(store.as_ref(), id, pref, offline)? {
                return Ok(track);
            }
            if offline {
                return Err(Error::Engine(downloads::OFFLINE_UNPINNED_MESSAGE.into()));
            }
            let Some((dev, mut_, storefront)) = &creds else {
                return Err(Error::Unauthorized);
            };
            resolve_track_fallbacks(&agent, dev, mut_, storefront, id, &wants, |song_id| {
                account.as_ref()?.fairplay()?.hls_url(song_id)
            })
        })
    }

    fn lossless_status(&self) -> Result<LosslessStatus> {
        Ok(match self.account_opt() {
            Some(account) => account.status(),
            None => LosslessStatus {
                detail: "Lirel's FairPlay files are not installed".into(),
                ..LosslessStatus::default()
            },
        })
    }

    fn drm_sign_in(&self, apple_id: &str, password: &str) -> Result<DrmAuthStep> {
        // Apple's native sign-in has not been exercised alongside live decryption.
        self.stop()?;
        // Tracks resolved for another account must not play after this one signs in.
        self.forget_resolved();
        Ok(self.account()?.sign_in(apple_id, password))
    }

    fn drm_submit_code(&self, code: &str) -> Result<DrmAuthStep> {
        Ok(self.account()?.submit_code(code))
    }

    fn drm_resend_code(&self) -> Result<DrmAuthStep> {
        Ok(self.account()?.resend_code())
    }

    fn drm_cancel_sign_in(&self) -> Result<()> {
        self.account()?.cancel_sign_in();
        Ok(())
    }

    fn drm_sign_out(&self) -> Result<()> {
        self.stop()?;
        self.forget_resolved();
        let signed_out = self.account()?.sign_out();
        if let Some(store) = &self.store {
            // The keys of the downloads went with the account.
            let _ = store.clear_drm_leases();
        }
        // Also cancel anything played or prefetched while the account was signing out.
        self.stop()?;
        self.forget_resolved();
        signed_out
    }

    fn drm_account(&self) -> Result<DrmAccount> {
        self.account()?.account()
    }

    fn set_credentials(&self, creds: &Credentials) -> Result<()> {
        let mut current = lock(&self.creds);
        if *current == *creds {
            return Ok(());
        }
        *current = creds.clone();
        *lock(&self.web_token) =
            (!creds.developer_token.is_empty()).then(|| creds.developer_token.clone());
        // Tracks resolved with other tokens or for another storefront must not come back.
        self.forget_resolved();
        Ok(())
    }

    fn output_devices(&self) -> Result<Vec<AudioOutputDevice>> {
        let exact = match &*lock(&self.state) {
            PlaybackState::Active(c) => c.is_bit_perfect(),
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => o.renditions.request.bit_perfect,
            PlaybackState::Idle | PlaybackState::Resolving { .. } => false,
        };
        let chosen = {
            let settings = lock(&self.settings);
            // Bit-perfect sound stays where it is when the system default changes, or the chosen
            // device is plugged in again.
            let on = settings.session.current().filter(|_| exact);
            on.or_else(|| settings.device.clone())
        };
        let devices = lyra_audio::output_devices().map_err(audio_err)?;
        Ok(map_output_devices(devices, chosen.as_deref()))
    }

    fn set_output_device(&self, device_id: &str) -> Result<()> {
        let device = (!device_id.is_empty()).then(|| device_id.to_owned());
        let elsewhere = self.plays_elsewhere(device.as_deref());
        let mut state = lock(&self.state);
        {
            let mut settings = lock(&self.settings);
            let over = settings.session.has_ended();
            if settings.device == device && !elsewhere && !over {
                return Ok(());
            }
            settings.device = device;
            // One that was refused stays over, also while its player is still closing. Play opens
            // the song on the new device.
            if !over {
                settings.session = Default::default();
            }
        }
        if let PlaybackState::Opening(o) = &*state
            && o.renditions.request.needs_output()
        {
            // It is being opened in the rendition for the old output.
            let at = o.offset;
            let seek = self.bump_seek();
            return self.reopen(state, at, seek);
        }
        // Other pending opens read the latest target before starting the player.
        // An active stream keeps its target and needs to move.
        let PlaybackState::Active(c) = &mut *state else {
            return Ok(());
        };
        c.sync_transition(&self.loudness_cache, &self.loudness_saver);
        let done = match c.player.state() {
            AudioState::Finished => true,
            // Bit-perfect output that failed only opens again for `play`.
            AudioState::Failed(_) => c.is_bit_perfect(),
            _ => false,
        };
        if done || c.player.is_stopped() {
            return Ok(());
        }
        if c.is_bit_perfect() && lock(&self.settings).session.has_ended() {
            if !c.player.is_paused() {
                return Ok(());
            }
            // Its output was unplugged, which paused it. It waits for Play on the new one.
            lock(&self.settings).session = Default::default();
        }
        let at = c.position();
        c.stop();
        let seek = self.bump_seek();
        self.reopen(state, at, seek)
    }

    fn set_equalizer(&self, eq: &EqualizerSettings) -> Result<()> {
        let eq = equalizer_of(eq);
        let state = lock(&self.state);
        lock(&self.settings).equalizer = eq;
        if let PlaybackState::Active(c) = &*state {
            c.player.set_equalizer(eq);
        }
        Ok(())
    }

    fn set_transition_mode(&self, mode: TransitionMode) -> Result<()> {
        let mode = mode.normalized();
        {
            let state = lock(&self.state);
            lock(&self.settings).transition_mode = mode;
            if let PlaybackState::Active(c) = &*state {
                c.player.set_transition_mode(mode);
            }
        }
        self.monitor_wake.notify();
        Ok(())
    }

    fn set_loudness_norm(&self, settings: LoudnessSettings) -> Result<()> {
        let settings = settings.normalized();
        let state = lock(&self.state);
        lock(&self.settings).loudness_norm = settings;
        if let PlaybackState::Active(c) = &*state {
            c.player
                .set_loudness_norm(settings.enabled, settings.target_lufs);
        }
        Ok(())
    }

    fn set_sing_along(&self, settings: SingAlongSettings) -> Result<()> {
        let settings = settings.normalized();
        let state = lock(&self.state);
        lock(&self.settings).sing_along = settings;
        if let PlaybackState::Active(c) = &*state {
            c.player.set_sing_along(settings);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_stream::{
        catalog::Song,
        hls::{AacVariant, AlacVariant, CbcsMedia},
        stream::{Download, Selected},
    };
    use std::{sync::mpsc, time::Instant};

    const PROMPT: Duration = Duration::from_secs(2);
    const END: u64 = 130_000;
    const LOSSLESS: Want = Want::Alac { hi_res: false };
    const HIRES: Want = Want::Alac { hi_res: true };
    const HIGH_PREF: PlaybackPref = PlaybackPref::new(QualityPref::High, false);
    const LOSSLESS_PREF: PlaybackPref = PlaybackPref::new(QualityPref::Lossless, false);
    const HIRES_PREF: PlaybackPref = PlaybackPref::new(QualityPref::HiResLossless, false);

    fn playback() -> NativePlayback {
        NativePlayback::with_account(None)
    }

    fn ok_track(_: &Resolver, _: &str, _: Want, _: &AtomicBool) -> Result<StreamTrack> {
        Ok(resolved_track())
    }

    fn assert_st(pb: &NativePlayback, state: PlayerState, pos_secs: u64) {
        let st = pb.status().unwrap();
        assert_eq!(st.state, state);
        assert_eq!(st.position, Duration::from_secs(pos_secs));
    }

    fn song() -> Track {
        Track {
            id: "1".into(),
            duration_ms: 120_000,
            ..Track::default()
        }
    }

    fn queue(ids: &[&str]) -> Vec<Track> {
        ids.iter()
            .map(|id| Track {
                id: (*id).into(),
                ..Track::default()
            })
            .collect()
    }

    fn creds(mut_: &str) -> Credentials {
        Credentials {
            developer_token: "dev".into(),
            media_user_token: mut_.into(),
            storefront: "us".into(),
        }
    }

    fn fixture_m4a() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../lyra-audio/tests/fixtures/44100-16.m4a")
    }

    fn file_track() -> StreamTrack {
        let mut t = resolved_track();
        t.media.as_mut().unwrap().file_url = format!("file://{}", fixture_m4a().display());
        t
    }

    fn cached(pb: &NativePlayback) -> Vec<(String, PlaybackPref)> {
        let mut keys: Vec<_> = lock(&pb.resolved).tracks.keys().cloned().collect();
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        keys
    }

    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(PROMPT).ok()
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + PROMPT;
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_finished(alive: &Arc<()>) {
        wait_until("the worker to finish", || Arc::strong_count(alive) == 1);
    }

    fn resolved_track() -> StreamTrack {
        StreamTrack {
            song: Song {
                id: "1".into(),
                name: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 120_000,
                audio_traits: vec!["lossless".into()],
                enhanced_hls: None,
            },
            variant: Selected::Alac(AlacVariant {
                url: String::new(),
                rate: 96_000,
                bits: 24,
            }),
            media: Some(CbcsMedia {
                file_url: String::new(),
                init_range: None,
                ranges: Vec::new(),
                durations: Vec::new(),
                key_uris: Vec::new(),
            }),
            aac: None,
        }
    }

    #[test]
    fn an_expired_session_refuses_streams_and_downloads_without_their_own_key() {
        let status = |session_expired| LosslessStatus {
            session_expired,
            detail: "Sign in again.".into(),
            ..LosslessStatus::default()
        };
        let keyed = |mut track: StreamTrack, key: &str| {
            track.media.as_mut().unwrap().key_uris = vec![key.into()];
            track
        };
        let song = "skd://itunes.apple.com/1/c6";
        let (stream, download) = (keyed(resolved_track(), song), keyed(file_track(), song));
        for track in [&stream, &download] {
            let refused = expired_error(&status(true), track).expect("a refusal");
            assert_eq!(refused.to_string(), "Sign in again.");
            // Also the status in Offline Mode, where downloads play from their kept keys.
            assert!(expired_error(&status(false), track).is_none());
        }
        assert!(expired_error(&status(true), &keyed(file_track(), "sinf:00:00")).is_none());

        let lookup = |expired, id| {
            lookup_error(&status(expired), id, Error::Engine("no stream".into())).to_string()
        };
        assert_eq!(lookup(true, "1"), "Sign in again.");
        assert_eq!(lookup(true, "i.Upload"), "no stream");
        assert_eq!(lookup(false, "1"), "no stream");
    }

    #[test]
    fn atmos_falls_back_through_preferred_stereo_quality_then_aac() {
        let playback = NativePlayback::with_account(None);
        let tried = Arc::new(Mutex::new(Vec::new()));
        let seen = tried.clone();
        let pref = PlaybackPref::new(QualityPref::HiResLossless, true);
        let result = playback.play_resolving(&song(), pref, 130_000, move |_, _, want, _| {
            lock(&seen).push(want);
            match want {
                Want::Aac => Ok(resolved_track()),
                _ => Err(Error::Engine("missing".into())),
            }
        });
        assert!(result.is_ok());
        assert_eq!(
            *lock(&tried),
            vec![
                Want::Atmos,
                Want::DolbyAudio,
                Want::Alac { hi_res: true },
                Want::Aac
            ]
        );
    }

    #[test]
    fn atmos_falls_back_directly_to_aac_when_stereo_quality_is_high() {
        let playback = NativePlayback::with_account(None);
        let tried = Arc::new(Mutex::new(Vec::new()));
        let seen = tried.clone();
        let pref = PlaybackPref::new(QualityPref::High, true);
        let result = playback.play_resolving(&song(), pref, 130_000, move |_, _, want, _| {
            lock(&seen).push(want);
            match want {
                Want::Aac => Ok(resolved_track()),
                _ => Err(Error::Engine("no atmos".into())),
            }
        });
        assert!(result.is_ok());
        assert_eq!(
            *lock(&tried),
            vec![Want::Atmos, Want::DolbyAudio, Want::Aac]
        );
    }

    #[test]
    fn unauthorized_or_missing_atmos_does_not_retry() {
        for err in [
            Error::Unauthorized,
            stream_err(lyra_stream::Error::SongUnavailable("removed".into())),
        ] {
            let playback = NativePlayback::with_account(None);
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = calls.clone();
            let pref = PlaybackPref::new(QualityPref::Lossless, true);
            let err_is_auth = matches!(err, Error::Unauthorized);
            let result = playback.play_resolving(&song(), pref, 130_000, move |_, _, want, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                assert_eq!(want, Want::Atmos);
                if err_is_auth {
                    Err(Error::Unauthorized)
                } else {
                    Err(Error::SongUnavailable)
                }
            });
            if err_is_auth {
                assert!(matches!(result, Err(Error::Unauthorized)));
            } else {
                assert!(matches!(result, Err(Error::SongUnavailable)));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    fn signed_out_playback() -> (NativePlayback, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lyra-player-test-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let account = Account::new(Paths {
            library: dir.join("libhybris-core.so"),
            linker_dir: dir.clone(),
            lib64_dir: dir.clone(),
            base_dir: dir.clone(),
        });
        (NativePlayback::with_account(Some(account)), dir)
    }

    /// Controls for a hanging resolve/prefetch lookup.
    struct Gate {
        started: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
        alive: Arc<()>,
    }

    impl Gate {
        fn finish(self) {
            let _ = self.release.send(());
            drop(self.started);
            wait_finished(&self.alive);
        }
    }
    fn gated_resolve() -> (
        impl Fn(&str, PlaybackPref) -> Result<StreamTrack> + Send + 'static,
        Gate,
    ) {
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let alive = Arc::new(());
        let held = alive.clone();
        let resolve = move |_: &str, _: PlaybackPref| {
            let _held = &held;
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            Ok(resolved_track())
        };
        (
            resolve,
            Gate {
                started,
                release,
                alive,
            },
        )
    }

    fn slow_play(
        playback: &Arc<NativePlayback>,
        start_ms: u64,
    ) -> (Gate, mpsc::Receiver<Result<StreamQuality>>) {
        let (resolve, gate) = gated_resolve();
        let (done_tx, done) = mpsc::channel();
        let p = playback.clone();
        thread::spawn(move || {
            let _ = done_tx.send(p.play_resolving(
                &song(),
                HIGH_PREF,
                start_ms,
                move |_, id, _, _| resolve(id, HIGH_PREF),
            ));
        });
        gate.started.recv_timeout(PROMPT).expect("resolve started");
        (gate, done)
    }

    #[test]
    fn pause_during_catalog_resolution_is_carried_to_stream_open() {
        let pb = Arc::new(playback());
        let p = pb.clone();
        // Opening past the end exercises the handoff without FairPlay or PipeWire.
        let result = pb.play_resolving(&song(), HIGH_PREF, 130_000, move |_, _, _, _| {
            assert_eq!(p.status().unwrap().state, PlayerState::Loading);
            p.pause().unwrap();
            assert_eq!(p.status().unwrap().state, PlayerState::Paused);
            p.resume().unwrap();
            assert_eq!(p.status().unwrap().state, PlayerState::Loading);
            p.pause().unwrap();
            Ok(resolved_track())
        });
        assert!(result.is_ok());
        assert!(matches!(&*lock(&pb.state), PlaybackState::Ended(o) if o.paused));
        assert_st(&pb, PlayerState::Paused, 120);
    }

    #[test]
    fn upload_stays_loading_until_its_head_arrives() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let mut pb = playback();
        pb.agent = lyra_stream::Agent::new_with_defaults();
        let pb = Arc::new(pb);
        let player = pb.clone();
        let worker = thread::spawn(move || {
            let upload = Track {
                id: "i.upload".into(),
                ..song()
            };
            player.play_resolving(&upload, HIGH_PREF, 0, move |_, id, _, _| {
                let mut track = resolved_track();
                track.song.id = id.to_owned();
                track.variant = Selected::File { url: url.clone() };
                track.media = None;
                Ok(track)
            })
        });
        listener.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let mut socket = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && start.elapsed() < PROMPT =>
                {
                    thread::sleep(POLL);
                }
                Err(e) => panic!("missing upload request: {e}"),
            }
        };
        // On Windows it takes after the listener.
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(PROMPT)).unwrap();
        let first = BufReader::new(&socket).lines().next().unwrap().unwrap();
        assert_eq!(first, "GET /upload HTTP/1.1");
        assert_eq!(pb.status().unwrap().state, PlayerState::Loading);
        let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp).unwrap();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn catalog_failure_clears_the_loading_state() {
        let pb = playback();
        let fail = |_: &Resolver, _: &str, _: Want, _: &AtomicBool| Err(Error::Engine("x".into()));
        assert!(
            pb.play_resolving(&Track::default(), HIGH_PREF, 0, fail)
                .is_err()
        );
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn unauthorized_lossless_does_not_retry_as_aac() {
        let pb = playback();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let res = pb.play_resolving(&song(), HIRES_PREF, END, move |_, _, w, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            assert_eq!(w, HIRES);
            Err(Error::Unauthorized)
        });
        assert!(matches!(res, Err(Error::Unauthorized)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn missing_catalog_song_does_not_retry_as_aac() {
        let pb = playback();
        let res = pb.play_resolving(&song(), LOSSLESS_PREF, 0, |_, _, want, _| {
            assert_ne!(want, Want::Aac);
            Err(stream_err(lyra_stream::Error::SongUnavailable("x".into())))
        });
        assert!(matches!(res, Err(Error::SongUnavailable)));
    }

    #[test]
    fn unavailable_lossless_still_retries_as_aac() {
        let pb = playback();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let res = pb.play_resolving(&song(), HIRES_PREF, END, move |_, _, w, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            if w == Want::Aac {
                Ok(resolved_track())
            } else {
                Err(Error::Engine("no lossless version".into()))
            }
        });
        assert!(res.is_ok() && calls.load(Ordering::SeqCst) == 2);
    }

    #[test]
    fn signed_out_account_points_to_apple_id_sign_in() {
        let (pb, dir) = signed_out_playback();
        let res = pb.play_resolving(&song(), HIGH_PREF, 0, ok_track);
        let _ = std::fs::remove_dir_all(&dir);
        match res {
            Err(Error::Other(msg)) => assert!(msg.contains("Apple ID in Settings"), "{msg}"),
            other => panic!("expected a sign-in hint, got {other:?}"),
        }
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn quality_pref_maps_to_stream_want() {
        assert_eq!(want_for(QualityPref::High), Want::Aac);
        assert_eq!(want_for(QualityPref::Lossless), LOSSLESS);
        assert_eq!(want_for(QualityPref::HiResLossless), HIRES);
        assert_eq!(wants_for(HIGH_PREF), vec![Want::Aac]);
        assert_eq!(wants_for(LOSSLESS_PREF), vec![LOSSLESS, Want::Aac]);
        assert_eq!(wants_for(HIRES_PREF), vec![HIRES, Want::Aac]);
        assert_eq!(
            wants_for(PlaybackPref::new(QualityPref::High, true)),
            vec![Want::Atmos, Want::DolbyAudio, Want::Aac]
        );
        assert_eq!(
            wants_for(PlaybackPref::new(QualityPref::Lossless, true)),
            vec![Want::Atmos, Want::DolbyAudio, LOSSLESS, Want::Aac]
        );
        assert_eq!(
            wants_for(PlaybackPref::new(QualityPref::HiResLossless, true)),
            vec![Want::Atmos, Want::DolbyAudio, HIRES, Want::Aac]
        );
    }

    #[test]
    fn apple_binaural_is_gated_by_output_spatial_mode_and_bit_perfect() {
        let base = PlaybackPref::with_spatial(QualityPref::Lossless, true, SpatialMode::On)
            .with_apple_binaural(true);
        assert!(base.wants_apple_binaural() && base.needs_output());
        assert_eq!(
            wants_for(base),
            vec![
                Want::Binaural,
                Want::Atmos,
                Want::DolbyAudio,
                LOSSLESS,
                Want::Aac
            ]
        );
        let headphone = PlaybackPref {
            spatial_only: true,
            ..base
        }
        .for_output(true, false);
        assert!(headphone.apple_binaural && headphone.dolby_atmos);
        assert_eq!(
            wants_for(headphone),
            vec![Want::Binaural, Want::Atmos, LOSSLESS, Want::Aac]
        );

        // A 5.1/7.1 sink keeps native Dolby Atmos surround, never the 2-channel binaural mix.
        let surround = base.for_output(true, true);
        assert!(!surround.apple_binaural && surround.dolby_atmos);
        assert_eq!(
            wants_for(surround),
            vec![Want::Atmos, Want::DolbyAudio, LOSSLESS, Want::Aac]
        );
        // 2-channel speakers with Auto spatial are stereo, not binaural.
        let speakers = base.for_output(false, false);
        assert!(!speakers.apple_binaural && speakers.dolby_atmos);
        assert!(!wants_for(speakers).contains(&Want::Binaural));

        // Spatial Audio Off never picks the pre-rendered binaural rendition.
        let off = PlaybackPref::with_spatial(QualityPref::Lossless, true, SpatialMode::Off)
            .with_apple_binaural(true);
        assert!(!off.wants_apple_binaural() && !off.needs_output());
        assert!(!off.for_output(true, false).apple_binaural);
        assert!(!wants_for(off).contains(&Want::Binaural));

        // Bit-perfect bypasses the feature at runtime while keeping saved settings intact.
        let exact = base.with_bit_perfect(true);
        assert!(!exact.apple_binaural && !exact.dolby_atmos);
        assert_eq!(wants_for(exact), vec![LOSSLESS, Want::Aac]);
        assert!(
            base.apple_binaural,
            "the original preference is not mutated"
        );
        // Atmospheric fallback for a song without a binaural variant keeps the old order.
        let fallback = PlaybackPref::with_spatial(QualityPref::High, true, SpatialMode::On)
            .with_apple_binaural(true);
        let tries = Arc::new(Mutex::new(Vec::new()));
        let seen = tries.clone();
        let track = lookup_with_fallback("1", fallback, &AtomicBool::new(false), |want| {
            lock(&seen).push(want);
            match want {
                Want::Binaural => Err(Error::Engine("no binaural".into())),
                Want::Atmos => Ok(resolved_track()),
                _ => Err(Error::Engine("not reached".into())),
            }
        })
        .unwrap();
        assert!(!track.is_binaural());
        assert_eq!(*lock(&tries), vec![Want::Binaural, Want::Atmos]);

        // And the pre-rendered track itself reports honest AAC quality with spatial output.
        let mut binaural = resolved_track();
        binaural.variant = Selected::Aac(AacVariant {
            url: "https://cdn.test/binaural.m3u8".into(),
            bitrate_kbps: 256,
            binaural: true,
        });
        assert_eq!(track_want(&binaural, fallback), Want::Binaural);
        let quality = track_quality(&binaural);
        assert_eq!(quality.codec, "aac");
        assert_eq!(quality.bitrate_kbps, Some(256));
        assert_eq!(quality.channels, Some(2));
        assert!(quality.spatial && quality.is_binaural());
        assert_eq!(quality.channels_label(), Some("Binaural"));
        assert_eq!(quality.label(), "256 kbps AAC");
        assert!(!quality.is_atmos() && !quality.is_dolby_audio() && !quality.is_dolby());
    }

    #[test]
    fn volume_and_equalizer_conversion() {
        assert_eq!([0, 50, 100, 200].map(volume_of), [0.0, 0.5, 1.0, 1.0]);
        let mut eq = EqualizerSettings {
            enabled: false,
            auto_preamp: false,
            preamp: 3.0,
            bands: [2.0; 10],
            ..EqualizerSettings::default()
        };
        assert_eq!(equalizer_of(&eq), None);
        eq.enabled = true;
        let want_eq = Equalizer {
            preamp_db: 3.0,
            auto_preamp: false,
            bands_db: [2.0; 10],

            parametric: Default::default(),
        };
        assert_eq!(equalizer_of(&eq), Some(want_eq));
        eq.auto_preamp = true;
        assert_eq!(
            equalizer_of(&eq),
            Some(Equalizer {
                preamp_db: 3.0,
                auto_preamp: true,
                bands_db: [2.0; 10],

                parametric: Default::default(),
            })
        );

        // In parametric mode only the parametric filters reach the player; the 10-band
        // curve stays saved without affecting the output.
        eq.mode = EqualizerMode::Parametric;
        assert!(eq.parametric.push(lyra_core::ParamFilter {
            kind: lyra_core::ParamFilterKind::Peak,
            frequency: 1_500.0,
            gain: 4.0,
            q: 2.0,
            ..lyra_core::ParamFilter::default()
        }));
        assert_eq!(
            equalizer_of(&eq),
            Some(Equalizer {
                preamp_db: 3.0,
                auto_preamp: true,
                bands_db: [0.0; 10],
                parametric: eq.parametric,
            })
        );
    }

    #[test]
    fn stream_auth_errors_map_to_unauthorized() {
        use lyra_stream::Error as E;
        assert!(matches!(stream_err(E::Status(401)), Error::Unauthorized));
        assert!(matches!(stream_err(E::Status(403)), Error::Unauthorized));
        assert!(matches!(stream_err(E::Status(500)), Error::Engine(_)));
        assert!(matches!(
            stream_err(E::Unavailable("x".into())),
            Error::Engine(_)
        ));
    }

    #[test]
    fn opening_state_reports_loading_and_tracks_pause() {
        let track = resolved_track();
        let quality = track_quality(&track);
        let mut state = PlaybackState::Opening(Opening {
            id: "1".into(),
            meta: TrackMeta::default(),
            renditions: Renditions::new(HIRES_PREF, HIRES, track),
            offset: Duration::from_secs(42),
            quality,
            duration: Duration::from_secs(120),
            paused: false,
        });
        let st = state.status();
        assert_eq!(st.state, PlayerState::Loading);
        assert_eq!(st.track_id.as_deref(), Some("1"));
        assert_eq!(st.position, Duration::from_secs(42));
        assert_eq!(st.duration, Duration::from_secs(120));
        assert_eq!(st.quality.as_ref().unwrap().sample_rate, Some(96_000));
        assert_eq!(st.render_sample_rate, None);
        state.set_paused(true);
        assert!(matches!(&state, PlaybackState::Opening(o) if o.paused));
        state.set_paused(false);
        assert!(matches!(&state, PlaybackState::Opening(o) if !o.paused));
    }

    #[test]
    fn previous_and_repeat_reuse_both_prefetched_and_fresh_tracks() {
        let pb = playback();
        let tracks = queue(&["a", "b"]);
        let pref = ("a".into(), HIGH_PREF);
        lock(&pb.resolved).tracks.insert(pref, resolved_track());
        pb.play(&tracks[0], HIGH_PREF, END).unwrap();
        assert!(cached(&pb).is_empty());
        pb.play_resolving(&tracks[1], HIGH_PREF, END, ok_track)
            .unwrap();
        pb.prefetch_with(&[], HIGH_PREF, |_, _| unreachable!())
            .unwrap();
        for i in [0, 0, 1] {
            let no_net = |_: &Resolver, _: &str, _: Want, _: &AtomicBool| panic!("unexpected");
            pb.play_resolving(&tracks[i], HIGH_PREF, END, no_net)
                .unwrap();
        }
        let (_, hit) = pb
            .resolver()
            .resolve("a", HIRES_PREF, || Ok(resolved_track()))
            .unwrap();
        assert!(!hit, "another quality needs its own lookup");
    }

    #[test]
    fn recent_tracks_expire_before_the_first_url_and_never_extend_the_fallback_ttl() {
        let mut recent = Recent::default();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let key = ("a".to_owned(), HIGH_PREF);
        let mut track = resolved_track();
        let at = |s| now + Duration::from_secs(s);
        recent.insert(key.clone(), &track, now);
        assert!(recent.get(&key, at(299)).is_some() && recent.get(&key, at(300)).is_none());
        track.song.enhanced_hls = Some("https://cdn.test/master?Expires=3000".into());
        track.media.as_mut().unwrap().file_url =
            "https://cdn.test/media?hdnea=exp=2000~hmac=hash".into();
        track.aac = Some(AacVariant {
            url: "https://cdn.test/alternate?exp=1500".into(),
            bitrate_kbps: 256,
            binaural: false,
        });
        recent.insert(key.clone(), &track, now);
        assert!(recent.get(&key, at(379)).is_some() && recent.get(&key, at(380)).is_none());
        recent.insert(key.clone(), &track, at(400));
        assert!(recent.get(&key, at(400)).is_none());
    }

    #[test]
    fn recent_tracks_evict_the_least_recently_used_and_skip_pins() {
        let mut recent = Recent::default();
        let now = SystemTime::now();
        let key = |i: usize| (i.to_string(), HIGH_PREF);
        let mut track = resolved_track();
        for i in 0..8 {
            recent.insert(key(i), &track, now);
        }
        assert!(recent.get(&key(0), now).is_some());
        recent.insert(key(8), &track, now);
        assert!(recent.get(&key(0), now).is_some() && recent.get(&key(1), now).is_none());
        track.media.as_mut().unwrap().file_url = "file:///pinned".into();
        recent.insert(key(9), &track, now);
        assert!(recent.get(&key(9), now).is_none());
    }

    #[test]
    fn sign_out_and_token_changes_invalidate_recent_and_in_flight_tracks() {
        let (pb, dir) = signed_out_playback();
        let seed = || {
            let r = pb.resolver();
            assert!(
                !r.resolve("a", HIGH_PREF, || Ok(resolved_track()))
                    .unwrap()
                    .1
            );
            r
        };
        let old = seed();
        pb.drm_sign_out().unwrap();
        assert!(old.recent().is_err());
        let old = seed();
        let res = old.resolve("b", HIGH_PREF, || {
            pb.set_credentials(&creds("new"))?;
            Ok(resolved_track())
        });
        assert!(matches!(res, Err(Error::Unauthorized)));
        let new = seed();
        assert!(
            !new.resolve("b", HIGH_PREF, || Ok(resolved_track()))
                .unwrap()
                .1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cached_url_rejections_refresh_once_and_evict_a_failed_retry() {
        let new_url = "https://cdn.test/new";
        for status in [401, 403, 410, 500] {
            let pb = playback();
            let resolver = pb.resolver();
            let (track, _) = resolver
                .resolve("a", HIRES_PREF, || Ok(resolved_track()))
                .unwrap();
            let mut attempts = 0;
            let lookup = move |r: &Resolver, id: &str, q: PlaybackPref, _: &AtomicBool| {
                assert_eq!((id, q), ("a", HIRES_PREF));
                assert!(
                    r.recent()?
                        .get(&(id.into(), q), SystemTime::now())
                        .is_none()
                );
                let mut fresh = resolved_track();
                fresh.media.as_mut().unwrap().file_url = new_url.into();
                Ok(fresh)
            };
            let result = open_with_refresh(
                "a",
                Renditions::new(HIRES_PREF, HIRES, track),
                Some(resolver),
                None,
                || false,
                lookup,
                |r| {
                    attempts += 1;
                    if attempts == 1 || status == 410 {
                        Some(Err(lyra_stream::Error::Status(status)))
                    } else {
                        Some(Ok(r.track.media.unwrap().file_url))
                    }
                },
            )
            .unwrap();
            assert_eq!(attempts, if status == 500 { 1 } else { 2 });
            let hit = lock(&pb.recent).get(&("a".into(), HIRES_PREF), SystemTime::now());
            match status {
                410 => assert!(result.is_err() && hit.is_none()),
                500 => assert!(result.is_err() && hit.is_some()),
                _ => {
                    assert_eq!(result.unwrap(), new_url);
                    assert_eq!(hit.unwrap().media.unwrap().file_url, new_url);
                }
            }
        }
    }

    #[test]
    fn a_quality_switch_replaces_an_address_the_server_rejects() {
        let pb = playback();
        let at = |mut track: StreamTrack, url: &str| {
            track.media.as_mut().unwrap().file_url = url.into();
            track
        };
        let mut aac = at(resolved_track(), "https://cdn.test/aac");
        aac.variant = Selected::Aac(AacVariant {
            url: String::new(),
            bitrate_kbps: 256,
            binaural: false,
        });
        let mut renditions = Renditions::new(
            LOSSLESS_PREF,
            LOSSLESS,
            at(resolved_track(), "https://cdn.test/old"),
        );
        renditions.aac = Some(aac);
        let ctx = Prebuffer {
            resolver: pb.resolver(),
            fairplay: None,
            live: Arc::new(Mutex::new(Live {
                want: Want::Aac,
                quality: StreamQuality::default(),
                renditions,
                download: None,
            })),
            decoded: Decoder::open(fixture_m4a()).unwrap().handoff(),
            cancels: Arc::default(),
            remaining: Duration::ZERO,
            offset: Duration::ZERO,
            duration: Duration::ZERO,
            current_meta: TrackMeta::default(),
            settings: Arc::default(),
            loudness_cache: Arc::default(),
            loudness_saver: Arc::default(),
            bridge: None,
        };
        let open = |track: &StreamTrack| match track.media.as_ref().unwrap().file_url.as_str() {
            "https://cdn.test/new" => Ok(()),
            _ => Err(lyra_stream::Error::Status(403)),
        };
        let found = Arc::new(AtomicU64::new(0));
        let switch = |lookups: Arc<AtomicU64>| {
            let lookup = move |_: &Resolver, _: &str, pref, _: &AtomicBool| {
                assert_eq!(pref, LOSSLESS_PREF);
                lookups.fetch_add(1, Ordering::SeqCst);
                Ok(at(resolved_track(), "https://cdn.test/new"))
            };
            adapt::open_rendition(&ctx, true, lookup, open)
        };
        let (want, ..) = switch(found.clone()).expect("the stream opens again");
        assert_eq!(want, LOSSLESS);
        // Still AAC until the decoder takes the other one over.
        assert_eq!(lock(&ctx.live).track().codec(), Some(Codec::Aac));
        assert!(switch(found.clone()).is_some());
        assert_eq!(found.load(Ordering::SeqCst), 1, "the new address was kept");
    }

    #[test]
    fn a_failure_says_whether_the_song_did_not_arrive() {
        let failure = |url: String, reason: &str| {
            let mut track = file_track();
            track.media.as_mut().unwrap().file_url = url;
            let media = track.media.as_ref().unwrap();
            let download = Download::start_media(lyra_stream::agent(), media, 0, 1 << 20).unwrap();
            let handle = download.canceller();
            let begun = Instant::now();
            while !handle.is_failed() && !handle.is_complete() {
                assert!(begun.elapsed() < Duration::from_secs(20));
                thread::sleep(Duration::from_millis(20));
            }
            failure_of(Some(&handle), reason.into())
        };
        let unreachable = "https://127.0.0.1:9/";
        assert_eq!(failure(unreachable.into(), "decrypt"), Failure::Connection);
        let output = "output: the device cannot play the source format";
        assert_eq!(
            failure(unreachable.into(), output),
            Failure::Other(output.into())
        );
        let song = format!("file://{}", fixture_m4a().display());
        assert_eq!(failure(song, "decrypt"), Failure::Other("decrypt".into()));
        let upload = "file: network: request could not be completed";
        assert_eq!(failure_of(None, upload.into()), Failure::Connection);
    }

    /// Only Windows has this output, so everywhere else it is always refused.
    #[test]
    #[cfg(not(windows))]
    fn only_play_opens_a_refused_bit_perfect_output_again() {
        let pb = playback();
        let pref = HIRES_PREF.with_bit_perfect(true);
        let lookup = || {
            let url = file_track().media.unwrap().file_url;
            move |_: &Resolver, _: &str, _: PlaybackPref, _: &AtomicBool| {
                let mut track = resolved_track();
                track.variant = Selected::File { url };
                track.media = None;
                Ok(track)
            }
        };
        pb.play_with_lookup(&song(), pref, 0, lookup()).unwrap();
        wait_until("the missing output to fail", || {
            pb.status().unwrap().state == PlayerState::Error
        });
        let Some(Failure::Other(reason)) = pb.status().unwrap().failure else {
            panic!("an output error should keep its reason");
        };

        let seek = pb.seek_gen.load(Ordering::Acquire);
        pb.set_output_device("another-output").unwrap();
        assert_eq!(lock(&pb.settings).device.as_deref(), Some("another-output"));
        assert!(matches!(pb.seek(100), Err(Error::Engine(message)) if message == reason));
        assert_eq!(pb.seek_gen.load(Ordering::Acquire), seek);
        assert_eq!(pb.status().unwrap().state, PlayerState::Error);
        assert!(lock(&pb.settings).session.has_ended());

        let refused = |pb: &NativePlayback| {
            wait_until("the output to be refused", || {
                pb.status().unwrap().state == PlayerState::Error
                    && lock(&pb.settings).session.has_ended()
            });
        };
        pb.play_with_lookup(&song(), pref, 0, lookup()).unwrap();
        refused(&pb);
        pb.resume().unwrap();
        assert!(lock(&pb.settings).session.has_ended());
        assert_eq!(pb.seek_gen.load(Ordering::Acquire), seek + 1);
        // Play opens the song again, although nothing says that the device is gone.
        pb.resume_for(pb.want_paused(false), true).unwrap();
        assert_eq!(pb.seek_gen.load(Ordering::Acquire), seek + 2);
        refused(&pb);
    }

    #[test]
    fn playing_a_song_starts_a_session_that_failed_to_start_again() {
        let (pb, dir) = signed_out_playback();
        std::fs::write(dir.join("session-ready"), "1").unwrap();
        let account = pb.account().unwrap();
        account.restore();
        wait_until("the failed start", || !account.status().restoring);
        assert!(account.status().detail.contains("device-id is missing"));

        // The next start gets further, and the user hears what it says.
        std::fs::write(dir.join("device-id"), "wrong").unwrap();
        let error = pb.play_resolving(&song(), HIGH_PREF, 0, ok_track);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("does not hold"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_expired_address_is_replaced_before_the_stream_opens() {
        let mut old = resolved_track();
        old.media.as_mut().unwrap().file_url = "https://cdn.test/a?exp=1000".into();
        let mut opened = Vec::new();
        open_with_refresh(
            "a",
            Renditions::new(HIRES_PREF, HIRES, old),
            Some(playback().resolver()),
            None,
            || false,
            |_: &Resolver, _: &str, _, _: &AtomicBool| {
                let mut fresh = resolved_track();
                fresh.media.as_mut().unwrap().file_url = "https://cdn.test/fresh".into();
                Ok(fresh)
            },
            |r| {
                opened.push(r.track.media.unwrap().file_url);
                Some(Ok(()))
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(opened, ["https://cdn.test/fresh"]);
    }

    #[test]
    fn a_reopened_song_gets_the_rendition_for_its_new_output() {
        let pb = playback();
        // Spatial Audio On renders Atmos on any output, this machine's included.
        let request = PlaybackPref {
            spatial_only: true,
            ..PlaybackPref::with_spatial(QualityPref::Lossless, true, SpatialMode::On)
        };
        let desired = request.for_output(true, false);
        let mut atmos = resolved_track();
        atmos.media.as_mut().unwrap().file_url = "https://cdn.test/atmos".into();
        lock(&pb.recent).insert(("1".into(), desired), &atmos, SystemTime::now());

        let mut stereo = resolved_track();
        let settle = |track: &StreamTrack| {
            let open = Renditions::new(request.for_output(false, false), LOSSLESS, track.clone());
            pb.settle("1", open.for_request(request), None, || false)
                .unwrap()
                .0
        };
        let kept = settle(&stereo);
        assert_eq!(kept.track.media.unwrap().file_url, "");
        stereo.song.audio_traits = vec!["atmos".into()];
        let switched = settle(&stereo);
        assert_eq!((switched.request, switched.desired), (request, desired));
        assert_eq!(
            switched.track.media.unwrap().file_url,
            "https://cdn.test/atmos"
        );
        // A newer play or seek wins.
        let open = Renditions::new(request.for_output(false, false), LOSSLESS, stereo);
        assert!(
            pb.settle("1", open.for_request(request), None, || true)
                .is_none()
        );
    }

    #[test]
    fn seeking_to_the_end_finishes_without_a_stream() {
        let pb = playback();
        lock(&pb.resolved)
            .tracks
            .insert(("1".into(), LOSSLESS_PREF), resolved_track());
        pb.play(&queue(&["1"])[0], LOSSLESS_PREF, END).unwrap();
        assert_st(&pb, PlayerState::Ended, 120);
        pb.pause().unwrap();
        pb.seek(120_000).unwrap();
        assert_eq!(pb.status().unwrap().state, PlayerState::Paused);
        pb.resume().unwrap();
        assert_eq!(pb.status().unwrap().state, PlayerState::Ended);
    }

    #[test]
    fn stop_does_not_wait_for_a_slow_resolve() {
        let pb = Arc::new(playback());
        let (slow, old_play) = slow_play(&pb, 0);
        let p = pb.clone();
        assert!(matches!(within(move || p.stop()), Some(Ok(()))));
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);
        assert!(matches!(old_play.recv_timeout(PROMPT), Ok(Ok(_))));
        slow.finish();
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn newer_play_does_not_wait_for_an_older_resolve() {
        let pb = Arc::new(playback());
        let (slow, old_play) = slow_play(&pb, 0);
        let p = pb.clone();
        let newer = within(move || p.play_resolving(&song(), HIGH_PREF, END, ok_track));
        assert!(matches!(newer, Some(Ok(_))));
        assert_eq!(pb.status().unwrap().state, PlayerState::Ended);
        assert!(matches!(old_play.recv_timeout(PROMPT), Ok(Ok(_))));
        slow.finish();
        assert_st(&pb, PlayerState::Ended, 120);
    }

    #[test]
    fn seek_during_a_slow_resolve_moves_the_start() {
        let pb = Arc::new(playback());
        let (slow, play) = slow_play(&pb, 0);
        let p = pb.clone();
        assert!(matches!(within(move || p.seek(END)), Some(Ok(()))));
        assert_st(&pb, PlayerState::Loading, 130);
        slow.finish();
        assert!(matches!(play.recv_timeout(PROMPT), Ok(Ok(_))));
        assert_st(&pb, PlayerState::Ended, 120);
    }

    #[test]
    fn superseded_wait_abandons_the_worker_which_drops_its_result() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let (release, gate) = mpsc::channel::<()>();
        let (saw_tx, saw) = mpsc::channel();
        let started = Instant::now();
        let out = off_thread(
            "lyra-test",
            None,
            || true,
            move |abandoned| {
                let _ = gate.recv();
                let _ = saw_tx.send(abandoned.load(Ordering::Acquire));
                Dropped(flag)
            },
        );
        assert!(out.is_none() && started.elapsed() < PROMPT && !dropped.load(Ordering::Acquire));
        release.send(()).unwrap();
        assert_eq!(saw.recv_timeout(PROMPT), Ok(true));
        wait_until("late result drop", || dropped.load(Ordering::Acquire));
        assert!(matches!(
            off_thread("lyra-test", None, || false, |_| 7),
            Some(Ok(7))
        ));
    }

    #[test]
    fn a_skip_can_use_the_first_track_while_the_second_is_resolving() {
        let pb = playback();
        let (slow, gate) = gated_resolve();
        pb.prefetch_with(&queue(&["a", "b"]), HIGH_PREF, move |id, pref| {
            if id == "a" {
                Ok(resolved_track())
            } else {
                slow(id, pref)
            }
        })
        .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        let k = ("a".into(), HIGH_PREF);
        assert!(lock(&pb.resolved).tracks.remove(&k).is_some());
        gate.finish();
        assert_eq!(cached(&pb), [("b".into(), HIGH_PREF)]);
    }

    #[test]
    fn prebuffer_waits_for_resolution_and_rearms_on_queue_change() {
        let mut cache = Prefetched {
            desired: HIGH_PREF,
            next: Some("a".into()),
            ..Default::default()
        };
        let next = prebuffer::next_to_buffer;
        assert!(next(&cache, None).is_none());
        cache
            .tracks
            .insert(("a".into(), HIGH_PREF), resolved_track());
        let (generation, id, ..) = next(&cache, None).unwrap();
        assert_eq!(id, "a");
        assert!(next(&cache, Some(generation)).is_none());
        cache.generation += 1;
        cache.next = Some("b".into());
        cache
            .tracks
            .insert(("b".into(), HIGH_PREF), resolved_track());
        assert_eq!(next(&cache, Some(generation)).unwrap().1, "b");
    }

    #[test]
    fn plain_play_prebuffers_the_next_stream_without_fairplay() {
        use std::io::Read;

        let next = file_track();
        let mut upload = resolved_track();
        upload.song.id = "i.Uploaded".into();
        upload.variant = Selected::File {
            url: "https://example.com/upload.m4a".into(),
        };
        upload.media = None;
        assert_eq!(track_quality(&upload), StreamQuality::default());

        let mut decoder = Decoder::open(fixture_m4a()).unwrap();
        let resolver = playback().resolver();
        *lock(&resolver.resolved) = Prefetched {
            desired: HIGH_PREF,
            next: Some(next.song.id.clone()),
            tracks: [((next.song.id.clone(), HIGH_PREF), next)].into(),
            ..Default::default()
        };
        let task = Prebuffer {
            resolver,
            fairplay: None,
            live: Arc::new(Mutex::new(Live {
                want: Want::Aac,
                quality: track_quality(&upload),
                renditions: Renditions::new(HIGH_PREF, Want::Aac, upload),
                download: None,
            })),
            decoded: decoder.handoff(),
            cancels: Arc::default(),
            remaining: Duration::from_millis(1),
            offset: Duration::ZERO,
            duration: Duration::from_millis(1),
            current_meta: TrackMeta::default(),
            settings: Arc::default(),
            loudness_cache: Arc::default(),
            loudness_saver: Arc::default(),
            bridge: None,
        };
        let mut attempted = None;
        assert!(task.prepare_next(&mut attempted) && attempted.is_none());
        decoder.next_block().unwrap().unwrap();
        assert!(!task.prepare_next(&mut attempted));
        let mut head = prebuffer::take_head(&task.resolver.resolved, "1", HIGH_PREF).unwrap();
        wait_until("local file head ready", || head.init_ready());
        let mut bytes = [0; 8];
        head.download.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes[4..], b"ftyp");
        task.prepare_next(&mut attempted);
        assert!(lock(&task.resolver.resolved).head.is_none());
    }

    #[test]
    fn a_quality_change_while_paused_still_prepares_the_next_song() {
        let pb = playback();
        let mut decoder = Decoder::open(fixture_m4a()).unwrap();
        // The song playing was opened in AAC and stays so while it is paused.
        let task = Prebuffer {
            resolver: pb.resolver(),
            fairplay: None,
            live: Arc::new(Mutex::new(Live {
                want: Want::Aac,
                quality: StreamQuality::default(),
                renditions: Renditions::new(HIGH_PREF, Want::Aac, resolved_track()),
                download: None,
            })),
            decoded: decoder.handoff(),
            cancels: Arc::default(),
            remaining: Duration::from_millis(1),
            offset: Duration::ZERO,
            duration: Duration::from_millis(1),
            current_meta: TrackMeta::default(),
            settings: Arc::default(),
            loudness_cache: Arc::default(),
            loudness_saver: Arc::default(),
            bridge: None,
        };
        decoder.next_block().unwrap().unwrap();
        pb.prefetch_with(&queue(&["1"]), HIRES_PREF, |_, _| Ok(file_track()))
            .unwrap();
        wait_until("the next song", || !cached(&pb).is_empty());
        task.prepare_next(&mut None);
        assert!(prebuffer::take_head(&pb.resolved, "1", HIRES_PREF).is_some());
    }

    #[test]
    fn take_head_preserves_warmup_until_dropped() {
        let mut track = file_track();
        track.media.as_mut().unwrap().init_range = Some((0, 64));
        let media = track.media.as_ref().unwrap();
        let dl = Download::start_media(lyra_stream::agent(), media, 0, 64 * 1024).unwrap();
        let keys = lyra_fairplay::Canceller::default();
        let prefetched = Mutex::new(Prefetched {
            head: Some(prebuffer::Head {
                id: "1".into(),
                desired: HIGH_PREF,
                want: Want::Aac,
                renditions: Renditions::new(HIGH_PREF, Want::Aac, track.clone()),
                track,
                download: dl,
                warmup: Some(Cancel::keys(keys.clone())),
            }),
            ..Default::default()
        });
        let head = prebuffer::take_head(&prefetched, "1", HIGH_PREF).unwrap();
        wait_until("init range buffered", || head.init_ready());
        assert!(!keys.is_cancelled());
        drop(head);
        assert!(keys.is_cancelled());
    }

    #[test]
    fn an_opening_that_expired_or_failed_is_not_used() {
        let head = |track: StreamTrack| {
            let media = track.media.as_ref().unwrap();
            let agent = lyra_stream::agent();
            prebuffer::Head {
                id: "1".into(),
                desired: HIGH_PREF,
                want: Want::Aac,
                renditions: Renditions::new(HIGH_PREF, Want::Aac, track.clone()),
                download: Download::start_media(agent, media, 0, 64 * 1024).unwrap(),
                track,
                warmup: None,
            }
        };
        let take = |head| {
            let prefetched = Mutex::new(Prefetched {
                head: Some(head),
                ..Default::default()
            });
            prebuffer::take_head(&prefetched, "1", HIGH_PREF)
        };
        assert!(take(head(file_track())).is_some());

        let mut expired = file_track();
        expired.media.as_mut().unwrap().file_url += "?exp=1000";
        assert!(take(head(expired)).is_none());

        // The network was gone while it was downloaded ahead.
        let mut unreachable = file_track();
        unreachable.media.as_mut().unwrap().file_url = "https://127.0.0.1:9/".into();
        let failed = head(unreachable);
        let download = failed.download.canceller();
        let begun = Instant::now();
        while !download.is_failed() {
            assert!(begun.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(20));
        }
        assert!(take(failed).is_none());
    }

    #[test]
    fn late_prefetch_claim_cannot_change_the_next_track() {
        let pb = playback();
        let old = pb.claim_prefetch(HIGH_PREF, false);
        let ok = |_: &str, _: PlaybackPref| Ok(resolved_track());
        pb.prefetch_with(&queue(&["new"]), HIGH_PREF, ok).unwrap();
        pb.spawn_prefetch(old, &queue(&["old"]), HIGH_PREF, |_, _| unreachable!())
            .unwrap();
        assert_eq!(lock(&pb.resolved).next.as_deref(), Some("new"));
    }

    #[test]
    fn prefetch_finishing_after_sign_out_leaves_the_cache_empty() {
        let pb = playback();
        let (resolve, gate) = gated_resolve();
        pb.prefetch_with(&queue(&["a"]), HIGH_PREF, resolve)
            .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        pb.forget_resolved();
        gate.finish();
        assert!(cached(&pb).is_empty(), "stale prefetch came back");
    }

    #[test]
    fn prefetch_finishing_after_new_credentials_is_dropped() {
        let pb = playback();
        pb.set_credentials(&creds("old account")).unwrap();
        let (resolve, gate) = gated_resolve();
        pb.prefetch_with(&queue(&["a"]), HIGH_PREF, resolve)
            .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        pb.set_credentials(&creds("new account")).unwrap();
        gate.finish();
        assert!(cached(&pb).is_empty(), "stale prefetch came back");
    }

    #[test]
    fn unchanged_credentials_keep_the_prefetched_tracks() {
        let pb = playback();
        let c = creds("mut");
        pb.set_credentials(&c).unwrap();
        let k = ("a".into(), HIGH_PREF);
        lock(&pb.resolved).tracks.insert(k, resolved_track());
        pb.set_credentials(&c).unwrap();
        assert_eq!(cached(&pb), [("a".to_owned(), HIGH_PREF)]);
    }

    #[test]
    fn newer_prefetch_wins_over_an_older_one() {
        let pb = playback();
        let (slow, gate) = gated_resolve();
        pb.prefetch_with(&queue(&["a"]), HIGH_PREF, slow).unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        let new_alive = Arc::new(());
        let held = new_alive.clone();
        pb.prefetch_with(&queue(&["b"]), LOSSLESS_PREF, move |_, _| {
            let _held = &held;
            Ok(resolved_track())
        })
        .unwrap();
        wait_finished(&new_alive);
        let newer = [("b".to_owned(), LOSSLESS_PREF)];
        assert_eq!(cached(&pb), newer);
        gate.finish();
        assert_eq!(cached(&pb), newer);
    }

    #[test]
    fn device_check_overlaps_startup_and_falls_back_only_for_a_missing_sink() {
        let (started, running) = mpsc::channel();
        let (release, stream_ready) = mpsc::channel();
        let check = DeviceCheck::spawn(None, move || {
            started.send(()).unwrap();
            stream_ready.recv_timeout(PROMPT).unwrap();
            Some(Vec::new())
        });
        running.recv_timeout(PROMPT).unwrap();
        let mut output = Output {
            target: Some("sink.dac".into()),
            ..Output::default()
        };
        release.send(()).unwrap();
        check.wait(|| false).apply(&mut output);
        assert!(output.target.is_none());

        output.target = Some("sink.dac".into());
        DeviceCheck::spawn(None, || None)
            .wait(|| false)
            .apply(&mut output);
        assert_eq!(output.target.as_deref(), Some("sink.dac"));
    }

    #[test]
    fn a_superseded_open_abandons_a_running_device_check() {
        let (release, blocked) = mpsc::channel();
        let alive = Arc::new(());
        let held = alive.clone();
        let check = DeviceCheck::spawn(None, move || {
            let _held = held;
            let _ = blocked.recv();
            Some(Vec::new())
        });
        let sup = AtomicBool::new(false);
        assert!(within(move || check.wait(|| sup.swap(true, Ordering::AcqRel))).is_some());
        release.send(()).unwrap();
        wait_finished(&alive);
    }

    #[test]
    fn output_devices_list_playable_sinks() {
        use lyra_audio::DeviceKind as K;
        let sink = |name: &str, desc: &str, kind, available, is_default| lyra_audio::OutputDevice {
            node_name: name.into(),
            description: desc.into(),
            is_default,
            kind,
            available,
            channels: 2,
            surround_rear_51: true,
        };
        let raw = vec![
            sink("sink.speakers", "Speaker", K::Speaker, true, true),
            sink("sink.dac", "USB DAC", K::Usb, true, false),
            sink("sink.hdmi", "HDMI 1", K::Display, false, false),
        ];
        let def = map_output_devices(raw.clone(), None);
        let ids: Vec<_> = def.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["sink.speakers", "sink.dac"]);
        assert!(def[0].system_default && def[0].active && def[0].kind == OutputKind::Speaker);
        assert!(!def[1].system_default && !def[1].active && def[1].kind == OutputKind::Usb);

        let pinned = map_output_devices(raw.clone(), Some("sink.dac"));
        assert!(!pinned[0].active && pinned[1].active);
        for gone in ["sink.hdmi", "sink.gone"] {
            let fb = map_output_devices(raw.clone(), Some(gone));
            assert!(fb.len() == 2 && fb[0].active && !fb[1].active);
        }
        assert!(target_playable("sink.dac", Some(&raw)));
        assert!(!target_playable("sink.hdmi", Some(&raw)));
        assert!(!target_playable("sink.gone", Some(&raw)));
        assert!(target_playable("sink.gone", None));
    }

    #[test]
    fn aac_fallback_caches_under_desired_quality_for_instant_repeat() {
        let pb = playback();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let mut aac_track = resolved_track();
        aac_track.variant = Selected::Aac(AacVariant {
            url: String::new(),
            bitrate_kbps: 256,
            binaural: false,
        });
        let aac_copy = aac_track.clone();
        pb.play_resolving(&song(), LOSSLESS_PREF, END, move |_, _, w, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            if w == Want::Aac {
                Ok(aac_copy.clone())
            } else {
                Err(Error::Engine("no lossless".into()))
            }
        })
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let no_net = |_: &Resolver, _: &str, _: Want, _: &AtomicBool| panic!("should hit cache");
        pb.play_resolving(&song(), LOSSLESS_PREF, END, no_net)
            .unwrap();
        assert_eq!(track_want(&aac_track, LOSSLESS_PREF), Want::Aac);
    }

    #[test]
    fn signal_wakes_off_thread_and_cancels_immediately() {
        let signal = Signal::default();
        let flag = Arc::new(AtomicBool::new(false));
        let (started_tx, started) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let (sig, sup) = (signal.clone(), flag.clone());
        let job = move |_: &Arc<AtomicBool>| {
            let _ = started_tx.send(());
            let _ = gate.recv();
            42
        };
        let waiter = thread::spawn(move || {
            off_thread(
                "lyra-sig-test",
                Some(&sig),
                || sup.load(Ordering::Acquire),
                job,
            )
        });
        started.recv_timeout(PROMPT).unwrap();
        let t_cancel = Instant::now();
        flag.store(true, Ordering::Release);
        signal.notify();
        assert!(waiter.join().unwrap().is_none());
        assert!(t_cancel.elapsed() < Duration::from_millis(200));
        let _ = release.send(());
    }

    #[test]
    fn checked_devices_selects_atmos_layout_and_surround_positions_for_active_sink() {
        let mk = |name: &str,
                  kind: lyra_audio::DeviceKind,
                  channels: u8,
                  surround_rear_51: bool,
                  is_default: bool| {
            lyra_audio::OutputDevice {
                node_name: name.into(),
                description: name.into(),
                is_default,
                kind,
                available: true,
                channels,
                surround_rear_51,
            }
        };
        let checked = CheckedDevices(Some(vec![
            mk(
                "sink.stereo",
                lyra_audio::DeviceKind::Speaker,
                2,
                true,
                true,
            ),
            mk(
                "sink.headphones",
                lyra_audio::DeviceKind::Headphones,
                2,
                true,
                false,
            ),
            mk(
                "sink.bluetooth",
                lyra_audio::DeviceKind::Bluetooth,
                2,
                true,
                false,
            ),
            mk("sink.usb", lyra_audio::DeviceKind::Usb, 2, true, false),
            mk(
                "sink.avr51",
                lyra_audio::DeviceKind::Display,
                6,
                false,
                false,
            ),
            mk(
                "sink.avr71",
                lyra_audio::DeviceKind::Display,
                8,
                true,
                false,
            ),
        ]));
        let request = |spatial| PlaybackPref {
            spatial_only: true,
            ..PlaybackPref::with_spatial(QualityPref::Lossless, true, spatial)
        };
        for (target, spatial, atmos) in [
            (None, SpatialMode::Auto, false),
            (None, SpatialMode::On, true),
            (Some("sink.headphones"), SpatialMode::Auto, true),
            (Some("sink.headphones"), SpatialMode::Off, false),
            (Some("sink.usb"), SpatialMode::Auto, true),
            (Some("sink.avr51"), SpatialMode::Off, true),
            (Some("sink.gone"), SpatialMode::Auto, false),
        ] {
            let settled = checked.settle(target, request(spatial));
            assert_eq!(settled.dolby_atmos, atmos, "{target:?} {spatial:?}");
            // Dolby Audio has no binaural rendering, so only surround outputs get it.
            assert_eq!(
                wants_for(settled).contains(&Want::DolbyAudio),
                target == Some("sink.avr51"),
                "{target:?} {spatial:?}"
            );
        }
        assert!(
            !CheckedDevices(None)
                .settle(None, request(SpatialMode::Auto))
                .dolby_atmos
        );
        // Auto: binaural on headphones, Bluetooth & USB DACs, stereo on speakers, discrete on 5.1/7.1.
        assert_eq!(
            checked.atmos_layout(None, SpatialMode::Auto),
            ChannelLayout::Stereo
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.headphones"), SpatialMode::Auto),
            ChannelLayout::Binaural
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.bluetooth"), SpatialMode::Auto),
            ChannelLayout::Binaural
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.usb"), SpatialMode::Auto),
            ChannelLayout::Binaural
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.avr51"), SpatialMode::Auto),
            ChannelLayout::Surround51
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.avr71"), SpatialMode::Auto),
            ChannelLayout::Surround71
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.gone"), SpatialMode::Auto),
            ChannelLayout::Stereo
        );
        // On forces binaural on 2ch speakers, but keeps discrete surround on 5.1/7.1.
        assert_eq!(
            checked.atmos_layout(None, SpatialMode::On),
            ChannelLayout::Binaural
        );
        assert_eq!(
            checked.atmos_layout(Some("sink.avr51"), SpatialMode::On),
            ChannelLayout::Surround51
        );
        // Off uses plain stereo downmix even on headphones.
        assert_eq!(
            checked.atmos_layout(Some("sink.headphones"), SpatialMode::Off),
            ChannelLayout::Stereo
        );
        // Unknown device list honors SpatialMode::On.
        assert_eq!(
            CheckedDevices(None).atmos_layout(None, SpatialMode::On),
            ChannelLayout::Binaural
        );
        assert_eq!(
            CheckedDevices(None).atmos_layout(None, SpatialMode::Auto),
            ChannelLayout::Stereo
        );

        let mut out = Output {
            target: Some("sink.avr51".into()),
            ..Output::default()
        };
        checked.apply(&mut out);
        assert_eq!(out.target.as_deref(), Some("sink.avr51"));
        assert!(!out.surround_rear_51);

        let mut out_missing = Output {
            target: Some("sink.gone".into()),
            surround_rear_51: false,
            ..Output::default()
        };
        checked.apply(&mut out_missing);
        assert!(out_missing.target.is_none());
        assert!(out_missing.surround_rear_51);
    }

    #[test]
    fn transition_mode_and_same_album_sequencing_behave_cleanly() {
        let pb = playback();
        assert_eq!(lock(&pb.settings).transition_mode, TransitionMode::Gapless);
        pb.set_transition_mode(TransitionMode::Crossfade {
            secs: 25.0,
            preserve_albums: true,
        })
        .unwrap();
        assert_eq!(
            lock(&pb.settings).transition_mode,
            TransitionMode::Crossfade {
                secs: lyra_core::MAX_CROSSFADE_SECS,
                preserve_albums: true,
            }
        );
        pb.set_transition_mode(TransitionMode::AutoMix).unwrap();
        assert_eq!(lock(&pb.settings).transition_mode, TransitionMode::AutoMix);

        let t1 = TrackMeta {
            id: String::new(),
            album_id: Some("alb-1".into()),
            album: "Album".into(),
            track_number: Some(1),
            disc_number: Some(1),
        };
        let t2 = TrackMeta {
            track_number: Some(2),
            ..t1.clone()
        };
        let t4 = TrackMeta {
            track_number: Some(4),
            ..t1.clone()
        };
        let d2_t1 = TrackMeta {
            track_number: Some(1),
            disc_number: Some(2),
            ..t1.clone()
        };
        let other_album = TrackMeta {
            id: String::new(),
            album_id: Some("alb-2".into()),
            album: "Other".into(),
            track_number: Some(2),
            disc_number: Some(1),
        };
        assert!(t1.same_album_sequential(&t2));
        assert!(t1.same_album_sequential(&d2_t1));
        assert!(!t1.same_album_sequential(&t4));
        assert!(!t1.same_album_sequential(&other_album));

        // Prefetch records next_meta alongside track ids.
        let mut upcoming_a = Track {
            id: "next-1".into(),
            album_id: Some("alb-1".into()),
            album: "Album".into(),
            track_number: Some(2),
            disc_number: Some(1),
            duration_ms: 210_000,
            ..Track::default()
        };
        pb.prefetch_with(
            &[upcoming_a.clone()],
            HIGH_PREF,
            |_, _| Ok(resolved_track()),
        )
        .unwrap();
        {
            let cache = lock(&pb.resolved);
            let (id, meta, dur) = cache.next_meta.as_ref().expect("next_meta recorded");
            assert_eq!(id, "next-1");
            assert_eq!(meta.track_number, Some(2));
            assert_eq!(*dur, 210_000);
        }
        upcoming_a.id = "next-2".into();
        pb.prefetch_with(&[upcoming_a], HIGH_PREF, |_, _| Ok(resolved_track()))
            .unwrap();
        assert_eq!(
            lock(&pb.resolved).next_meta.as_ref().map(|m| m.0.as_str()),
            Some("next-2")
        );
    }

    #[test]
    fn loudness_norm_and_sing_along_settings_and_priority_resolution() {
        let pb = playback();
        assert_eq!(
            lock(&pb.settings).loudness_norm,
            LoudnessSettings::default()
        );
        assert_eq!(lock(&pb.settings).sing_along, SingAlongSettings::default());

        pb.set_loudness_norm(LoudnessSettings {
            enabled: true,
            target_lufs: -14.0,
        })
        .unwrap();
        assert_eq!(
            lock(&pb.settings).loudness_norm,
            LoudnessSettings {
                enabled: true,
                target_lufs: -14.0,
            }
        );

        pb.set_sing_along(SingAlongSettings {
            enabled: true,
            vocal_level: 0.2,
        })
        .unwrap();
        assert_eq!(
            lock(&pb.settings).sing_along,
            SingAlongSettings {
                enabled: true,
                vocal_level: 0.2,
            }
        );

        // Priority: (1) cached measured LUFS > (2) iTunNORM SoundCheck > (3) None.
        let sc = SoundCheck {
            gain_db: -4.0, // implies -12.0 LUFS relative to -16 LUFS
            peak: Some(0.95),
        };
        assert_eq!(
            resolve_known_loudness(
                &pb.loudness_cache,
                "t1",
                Mix::Stereo,
                ChannelLayout::Stereo,
                None
            ),
            None
        );
        let from_sc = resolve_known_loudness(
            &pb.loudness_cache,
            "t1",
            Mix::Stereo,
            ChannelLayout::Stereo,
            Some(sc),
        )
        .expect("uses iTunNORM when uncached");
        assert!((from_sc.integrated_lufs - (-12.0)).abs() < 1e-4);
        // At target -14 LUFS, a -12 LUFS track wants -2 dB.
        assert!((from_sc.gain_db(-14.0) - (-2.0)).abs() < 0.01);

        // Recording a cached measurement overrides iTunNORM on subsequent plays.
        lock(&pb.loudness_cache).record("t1", -10.0, 0.99);
        let from_cache = resolve_known_loudness(
            &pb.loudness_cache,
            "t1",
            Mix::Stereo,
            ChannelLayout::Stereo,
            Some(sc),
        )
        .expect("uses cached LUFS over iTunNORM");
        assert!((from_cache.integrated_lufs - (-10.0)).abs() < 1e-4);
        assert!((from_cache.gain_db(-16.0) - (-6.0)).abs() < 0.01);
    }

    #[test]
    fn sound_check_keeps_the_levels_of_the_atmos_and_the_stereo_mix_apart() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        let atmos = lyra_audio::CompletedMeasurement {
            track_id: "1".into(),
            integrated_lufs: -18.0,
            peak: 0.5,
            measured_secs: 200.0,
            mix: Mix::Atmos,
            layout: ChannelLayout::Binaural,
            has_sound_check: true,
            start_offset: Duration::ZERO,
            duration: Some(Duration::from_secs(200)),
            complete: true,
        };
        assert!(record_completed_if_eligible(&cache, &atmos));
        // Apple says the stereo master is 8 dB too loud.
        let apple = Some(SoundCheck {
            gain_db: -8.0,
            peak: Some(0.99),
        });
        let gain = |mix, layout| {
            let known = resolve_known_loudness(&cache, "1", mix, layout, apple).unwrap();
            known.gain_db(-16.0)
        };
        let near = |mix, layout, want: f32| {
            assert!(
                (gain(mix, layout) - want).abs() < 0.01,
                "{}",
                gain(mix, layout)
            )
        };
        near(Mix::Stereo, ChannelLayout::Stereo, -8.0);
        near(Mix::Atmos, ChannelLayout::Binaural, 2.0);
        // Dolby Audio is lower on headphones than on a surround output, which hears it as it is.
        let in_stereo = lyra_audio::CompletedMeasurement {
            integrated_lufs: -20.0,
            mix: Mix::DolbyAudioInStereo,
            layout: ChannelLayout::Stereo,
            ..atmos
        };
        assert!(record_completed_if_eligible(&cache, &in_stereo));
        near(Mix::DolbyAudioInStereo, ChannelLayout::Stereo, 4.0);
        near(Mix::DolbyAudio, ChannelLayout::Surround51, -8.0);
        // Pre-rendered binaural AAC is its own mix: its measurement does not replace
        // stereo AAC, and the stereo AAC cache never supplies its level.
        let binaural = lyra_audio::CompletedMeasurement {
            integrated_lufs: -24.0,
            mix: Mix::Binaural,
            layout: ChannelLayout::Stereo,
            ..in_stereo
        };
        assert!(record_completed_if_eligible(&cache, &binaural));
        // A 0.5 (-6.02 dBFS) peak limits the wanted +8 dB boost to the -1 dBFS ceiling:
        // -1 - 20*log10(0.5) = 5.0206 dB.
        near(Mix::Binaural, ChannelLayout::Stereo, 5.0206);
        near(Mix::Stereo, ChannelLayout::Stereo, -8.0);
        near(Mix::Atmos, ChannelLayout::Binaural, 2.0);
        assert_eq!(lock(&cache).get("1:atmos:binaural"), Some((-18.0, 0.5)));
        assert_eq!(lock(&cache).get("1:dolby-audio-stereo"), Some((-20.0, 0.5)));
        assert_eq!(lock(&cache).get("1:dolby-audio"), None);
        assert_eq!(lock(&cache).get("1:binaural"), Some((-24.0, 0.5)));
        assert_eq!(lock(&cache).get("1"), None);

        // With a realistic low peak the same +8 dB binaural mixed gain is uncapped, and
        // another mix keeps its own uncapped gain and cache key.
        let low_binaural = lyra_audio::CompletedMeasurement {
            track_id: "3".into(),
            integrated_lufs: -24.0,
            peak: 0.1,
            mix: Mix::Binaural,
            ..binaural
        };
        assert!(record_completed_if_eligible(&cache, &low_binaural));
        let uncapped =
            resolve_known_loudness(&cache, "3", Mix::Binaural, ChannelLayout::Stereo, None)
                .unwrap();
        assert!((uncapped.gain_db(-16.0) - 8.0).abs() < 0.01);
        let low_stereo = lyra_audio::CompletedMeasurement {
            integrated_lufs: -20.0,
            peak: 0.1,
            mix: Mix::Stereo,
            layout: ChannelLayout::Stereo,
            ..low_binaural
        };
        assert!(record_completed_if_eligible(&cache, &low_stereo));
        let stereo_uncapped =
            resolve_known_loudness(&cache, "3", Mix::Stereo, ChannelLayout::Stereo, None).unwrap();
        assert!((stereo_uncapped.gain_db(-16.0) - 4.0).abs() < 0.01);
        assert_eq!(lock(&cache).get("3:binaural"), Some((-24.0, 0.1)));
        assert_eq!(lock(&cache).get("3"), Some((-20.0, 0.1)));
        assert_eq!(lock(&cache).get("3:atmos:binaural"), None);

        // A stereo measurement does not populate the binaural key, and binaural has no
        // stale stereo cache hit before its own measurement or iTunNORM.
        let isolated = Mutex::new(LoudnessCache::in_memory());
        assert!(record_measurement_if_eligible(
            &isolated,
            "2",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -12.0,
            0.9,
            Duration::ZERO,
            180.0,
            Duration::from_secs(180),
            true,
            false,
        ));
        assert_eq!(
            resolve_known_loudness(&isolated, "2", Mix::Binaural, ChannelLayout::Stereo, None),
            None
        );
        let from_sc =
            resolve_known_loudness(&isolated, "2", Mix::Binaural, ChannelLayout::Stereo, apple)
                .expect("binaural falls back to its own iTunNORM");
        assert!((from_sc.integrated_lufs - (-8.0)).abs() < 0.01);
        assert!(record_measurement_if_eligible(
            &isolated,
            "2",
            Mix::Binaural,
            ChannelLayout::Stereo,
            -19.0,
            0.7,
            Duration::ZERO,
            180.0,
            Duration::from_secs(180),
            true,
            true,
        ));
        assert_eq!(lock(&isolated).get("2"), Some((-12.0, 0.9)));
        assert_eq!(lock(&isolated).get("2:binaural"), Some((-19.0, 0.7)));
    }

    #[test]
    fn startup_migrates_v3_loudness_cache_and_persists_asynchronously() {
        let dir = std::env::temp_dir().join(format!(
            "lyra-player-loudness-migration-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loudness-cache.json");
        let legacy = r#"{
            "version": 3,
            "entries": {
                "1": {"integrated_lufs": -14.0, "peak": 0.9, "coverage": 0.98, "last_used": 1},
                "1:atmos": {"integrated_lufs": -11.0, "peak": 0.8, "coverage": 0.95, "last_used": 2},
                "1:dolby-audio": {"integrated_lufs": -18.0, "peak": 0.7, "coverage": 0.94, "last_used": 3}
            }
        }"#;
        std::fs::write(&path, legacy).unwrap();

        let playback =
            NativePlayback::with_parts(None, None, false, LoudnessCache::open(path.clone()));
        wait_until("v3 loudness cache migration to persist", || {
            !lock(&playback.loudness_cache).is_dirty()
                && std::fs::read_to_string(&path).is_ok_and(|raw| raw.contains("\"version\":5"))
        });

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\":5"), "{raw}");
        assert!(!raw.contains("\"1:atmos\""), "{raw}");
        assert!(raw.contains("\"1\""), "{raw}");
        assert!(raw.contains("\"1:dolby-audio\""), "{raw}");

        let mut reloaded = LoudnessCache::open(path);
        assert!(
            !reloaded.is_dirty(),
            "clean migrated v5 reload must not need saving"
        );
        assert_eq!(reloaded.get("1"), Some((-14.0, 0.9)));
        assert_eq!(reloaded.get("1:dolby-audio"), Some((-18.0, 0.7)));
        assert!(!reloaded.is_complete("1"));
        assert!(!reloaded.contains("1:atmos"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sound_check_keeps_each_atmos_render_layout_apart() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        let layouts = [
            ChannelLayout::Stereo,
            ChannelLayout::Binaural,
            ChannelLayout::Surround51,
            ChannelLayout::Surround71,
        ];
        // On a cache miss the current fMP4 rendition's Sound Check metadata applies to each
        // rendering of that rendition.
        let apple = Some(SoundCheck {
            gain_db: -4.0,
            peak: Some(0.95),
        });
        for layout in layouts {
            let known = resolve_known_loudness(&cache, "1", Mix::Atmos, layout, apple)
                .expect("metadata fallback for Atmos");
            assert!(
                (known.integrated_lufs - (-12.0)).abs() < 1e-4,
                "{layout:?}: {known:?}"
            );
        }
        // Measured levels are written and looked up under the repeated layout only.
        for (i, layout) in layouts.into_iter().enumerate() {
            let m = lyra_audio::CompletedMeasurement {
                track_id: "1".into(),
                integrated_lufs: -20.0 + i as f32,
                peak: 0.5,
                measured_secs: 200.0,
                mix: Mix::Atmos,
                layout,
                has_sound_check: false,
                start_offset: Duration::ZERO,
                duration: Some(Duration::from_secs(200)),
                complete: true,
            };
            assert!(record_completed_if_eligible(&cache, &m));
        }
        for (i, layout) in layouts.into_iter().enumerate() {
            let known = resolve_known_loudness(&cache, "1", Mix::Atmos, layout, None).unwrap();
            assert!(
                (known.integrated_lufs - (-20.0 + i as f32)).abs() < 1e-4,
                "{layout:?}: {known:?}"
            );
            let with_metadata =
                resolve_known_loudness(&cache, "1", Mix::Atmos, layout, apple).unwrap();
            assert!(with_metadata.peak == Some(0.5), "{layout:?}");
        }
        assert_eq!(
            resolve_known_loudness(&cache, "1", Mix::Stereo, ChannelLayout::Stereo, None),
            None
        );
        assert!(record_measurement_if_eligible(
            &cache,
            "2",
            Mix::Atmos,
            ChannelLayout::Surround71,
            -17.0,
            0.6,
            Duration::ZERO,
            200.0,
            Duration::from_secs(200),
            true,
            false,
        ));
        let written =
            resolve_known_loudness(&cache, "2", Mix::Atmos, ChannelLayout::Surround71, None)
                .unwrap();
        assert!((written.integrated_lufs - (-17.0)).abs() < 1e-4);
        assert!(
            resolve_known_loudness(&cache, "2", Mix::Atmos, ChannelLayout::Surround51, None)
                .is_none()
        );
    }

    fn completed_measurement(
        track_id: &str,
        integrated_lufs: f32,
        peak: f32,
        mix: Mix,
        layout: ChannelLayout,
    ) -> lyra_audio::CompletedMeasurement {
        lyra_audio::CompletedMeasurement {
            track_id: track_id.into(),
            integrated_lufs,
            peak,
            measured_secs: 200.0,
            mix,
            layout,
            has_sound_check: false,
            start_offset: Duration::ZERO,
            duration: Some(Duration::from_secs(200)),
            complete: true,
        }
    }

    #[test]
    fn atmos_match_gain_uses_reliable_layout_measurement_and_stereo_reference() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        // No render-specific measurement yet: never a blind boost from stereo/metadata alone.
        assert!(
            resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround51).is_none()
        );
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo),
        ));
        assert!(
            resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround51).is_none()
        );

        // A 0.97 partial render is cached for Sound Check but never trusted for fixed matching.
        let partial = lyra_audio::CompletedMeasurement {
            measured_secs: 194.0,
            ..completed_measurement("1", -20.0, 0.25, Mix::Atmos, ChannelLayout::Surround51)
        };
        assert!(record_completed_if_eligible(&cache, &partial));
        assert!(
            resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround51).is_none()
        );

        // Measured 5.1 Atmos is 6 dB quieter than the song's stereo master.
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -20.0, 0.25, Mix::Atmos, ChannelLayout::Surround51),
        ));
        let matched = resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround51)
            .expect("measured render and stereo reference match");
        assert!((matched.gain_db - 6.0).abs() < 0.01, "{matched:?}");
        // Other Atmos renderings stay isolated until measured themselves.
        assert!(resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Binaural).is_none());
        // Other mixes are never matched by this Atmos path.
        assert!(resolve_loudness_match(&cache, "1", Mix::Stereo, ChannelLayout::Stereo).is_none());
        assert!(
            resolve_loudness_match(&cache, "1", Mix::DolbyAudio, ChannelLayout::Surround51)
                .is_none()
        );

        // Peak headroom limits a quiet, high-peak render instead of boosting blindly.
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -22.0, 0.8, Mix::Atmos, ChannelLayout::Surround71),
        ));
        let limited = resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround71)
            .expect("measured render clamp");
        assert!(
            limited.gain_db > 0.5 && limited.gain_db < 1.0,
            "{limited:?}"
        );
    }

    #[test]
    fn atmos_match_ignores_metadata_and_requires_complete_stereo_reference() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -18.0, 0.2, Mix::Atmos, ChannelLayout::Binaural),
        ));
        // An Atmos measurement alone cannot establish the stereo reference.
        assert!(resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Binaural).is_none());

        // A 0.97 stereo reference is cached for Sound Check but not trusted for fixed matching.
        let partial_stereo = lyra_audio::CompletedMeasurement {
            measured_secs: 194.0,
            ..completed_measurement("1", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo)
        };
        assert!(record_completed_if_eligible(&cache, &partial_stereo));
        assert!(resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Binaural).is_none());

        // A complete same-id stereo reference enables fixed matching.
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo),
        ));
        let matched = resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Binaural)
            .expect("complete stereo cache reference");
        assert!((matched.gain_db - 4.0).abs() < 0.01, "{matched:?}");

        // Unproven completion and near-start seeks never feed fixed matching.
        let unproven = lyra_audio::CompletedMeasurement {
            complete: false,
            ..completed_measurement("2", -18.0, 0.2, Mix::Atmos, ChannelLayout::Binaural)
        };
        assert!(record_completed_if_eligible(&cache, &unproven));
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("2", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo),
        ));
        assert!(resolve_loudness_match(&cache, "2", Mix::Atmos, ChannelLayout::Binaural).is_none());

        let near_start = lyra_audio::CompletedMeasurement {
            start_offset: Duration::from_millis(500),
            measured_secs: 199.5,
            ..completed_measurement("3", -18.0, 0.2, Mix::Atmos, ChannelLayout::Binaural)
        };
        assert!(record_completed_if_eligible(&cache, &near_start));
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("3", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo),
        ));
        assert!(resolve_loudness_match(&cache, "3", Mix::Atmos, ChannelLayout::Binaural).is_none());
    }

    #[test]
    fn atmos_match_requires_same_song_and_ignores_binaural_mix() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        // A different song's complete stereo measurement is not a reference for this one.
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("other", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo),
        ));
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -20.0, 0.25, Mix::Atmos, ChannelLayout::Surround51),
        ));
        assert!(
            resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround51).is_none()
        );

        // A pre-rendered binaural AAC measurement cannot enable or receive Atmos matching.
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -14.0, 0.8, Mix::Stereo, ChannelLayout::Stereo),
        ));
        assert!(record_completed_if_eligible(
            &cache,
            &completed_measurement("1", -24.0, 0.5, Mix::Binaural, ChannelLayout::Stereo),
        ));
        assert!(
            resolve_loudness_match(&cache, "1", Mix::Binaural, ChannelLayout::Stereo).is_none()
        );
        assert!(resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Binaural).is_none());
        let matched = resolve_loudness_match(&cache, "1", Mix::Atmos, ChannelLayout::Surround51)
            .expect("complete same-song stereo reference");
        assert!((matched.gain_db - 6.0).abs() < 0.01, "{matched:?}");
    }

    #[test]
    fn complete_provenance_requires_zero_start_complete_flag_and_full_coverage() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        let dur = Duration::from_secs(200);
        let base = || completed_measurement("t", -14.0, 0.9, Mix::Stereo, ChannelLayout::Stereo);

        assert!(record_completed_if_eligible(&cache, &base()));
        assert!(lock(&cache).is_complete("t"));

        // Active measurements never carry completion provenance, even at EOF/full coverage.
        assert!(record_measurement_if_eligible(
            &cache,
            "active",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -14.0,
            0.9,
            Duration::ZERO,
            200.0,
            dur,
            true,
            false,
        ));
        assert!(lock(&cache).contains("active"));
        assert!(!lock(&cache).is_complete("active"));

        // A 0.97 partial is ordinary-cache eligible but never complete.
        let partial = lyra_audio::CompletedMeasurement {
            track_id: "partial".into(),
            measured_secs: 194.0,
            ..base()
        };
        assert!(record_completed_if_eligible(&cache, &partial));
        assert!(!lock(&cache).is_complete("partial"));

        // A planned AutoMix early exit with Sound Check metadata is not full playback:
        // never let a partial snippet overwrite the track's iTunNORM-level entry.
        let partial_sc = lyra_audio::CompletedMeasurement {
            track_id: "planned-sc".into(),
            measured_secs: 194.0,
            has_sound_check: true,
            complete: false,
            ..base()
        };
        assert!(!record_completed_if_eligible(&cache, &partial_sc));
        assert!(!lock(&cache).contains("planned-sc"));

        // A near-start seek rounds to near-full coverage but is not zero-start provenance.
        let seeked = lyra_audio::CompletedMeasurement {
            track_id: "seeked".into(),
            start_offset: Duration::from_millis(500),
            measured_secs: 199.5,
            ..base()
        };
        assert!(record_completed_if_eligible(&cache, &seeked));
        assert!(!lock(&cache).is_complete("seeked"));

        // Without the audio-side completion flag, full coverage is still unproven.
        let unproven = lyra_audio::CompletedMeasurement {
            track_id: "unproven".into(),
            complete: false,
            ..base()
        };
        assert!(record_completed_if_eligible(&cache, &unproven));
        assert!(!lock(&cache).is_complete("unproven"));

        // Unknown duration cannot prove full-track coverage.
        let unknown = lyra_audio::CompletedMeasurement {
            track_id: "unknown".into(),
            duration: None,
            ..base()
        };
        assert!(record_completed_if_eligible(&cache, &unknown));
        assert!(!lock(&cache).is_complete("unknown"));

        // Truncated EOF with only 75% of samples is not even ordinary-cache eligible.
        let truncated = lyra_audio::CompletedMeasurement {
            track_id: "truncated".into(),
            measured_secs: 150.0,
            ..base()
        };
        assert!(!record_completed_if_eligible(&cache, &truncated));
        assert!(!lock(&cache).contains("truncated"));

        // A proven complete measurement supersedes incomplete entries even at lower coverage.
        let complete_after_partial = lyra_audio::CompletedMeasurement {
            track_id: "partial".into(),
            measured_secs: 198.0,
            complete: true,
            ..base()
        };
        assert!(record_completed_if_eligible(
            &cache,
            &complete_after_partial
        ));
        assert!(lock(&cache).is_complete("partial"));

        let complete_after_seek = lyra_audio::CompletedMeasurement {
            track_id: "seeked".into(),
            measured_secs: 198.0,
            complete: true,
            ..base()
        };
        assert!(record_completed_if_eligible(&cache, &complete_after_seek));
        assert!(lock(&cache).is_complete("seeked"));

        // An active/live write can never downgrade a proven complete entry.
        assert!(!record_measurement_if_eligible(
            &cache,
            "t",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -30.0,
            0.1,
            Duration::ZERO,
            200.0,
            dur,
            true,
            false,
        ));
        assert_eq!(lock(&cache).get("t"), Some((-14.0, 0.9)));
        assert!(lock(&cache).is_complete("t"));
    }

    #[test]
    fn completed_measurements_keep_sound_check_per_same_id_occurrence() {
        let measurement = || lyra_audio::CompletedMeasurement {
            track_id: "same-id".into(),
            integrated_lufs: -14.0,
            peak: 0.9,
            measured_secs: 1.0,
            mix: Mix::Stereo,
            layout: ChannelLayout::Stereo,
            has_sound_check: true,
            start_offset: Duration::ZERO,
            duration: None,
            complete: true,
        };
        let cache = Mutex::new(LoudnessCache::in_memory());
        // Unknown duration + Sound Check metadata: a 1 s snippet is not accepted.
        assert!(!record_completed_if_eligible(&cache, &measurement()));
        assert!(!lock(&cache).contains("same-id"));
        // The next occurrence of the same track ID without metadata is independent.
        let plain = lyra_audio::CompletedMeasurement {
            has_sound_check: false,
            ..measurement()
        };
        assert!(record_completed_if_eligible(&cache, &plain));
        assert_eq!(lock(&cache).get("same-id"), Some((-14.0, 0.9)));

        // A missing (unmeasurable) occurrence leaves no flag behind for later occurrences.
        let cache = Mutex::new(LoudnessCache::in_memory());
        let too_short = lyra_audio::CompletedMeasurement {
            measured_secs: 0.2,
            ..measurement()
        };
        assert!(!record_completed_if_eligible(&cache, &too_short));
        assert!(record_completed_if_eligible(&cache, &plain));
        assert_eq!(lock(&cache).get("same-id"), Some((-14.0, 0.9)));

        // Active partial writes use the flag carried by that measurement too.
        let cache = Mutex::new(LoudnessCache::in_memory());
        let dur = Duration::from_secs(100);
        assert!(record_measurement_if_eligible(
            &cache,
            "same-id",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -15.0,
            0.5,
            Duration::ZERO,
            92.5,
            dur,
            false,
            false,
        ));
        assert!(!record_measurement_if_eligible(
            &cache,
            "same-id",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -17.0,
            0.4,
            Duration::ZERO,
            95.0,
            dur,
            false,
            true,
        ));
        assert_eq!(lock(&cache).get("same-id"), Some((-15.0, 0.5)));
    }

    #[test]
    fn sound_check_cache_rejects_seek_to_outro_and_short_skip_and_saves_full_play() {
        let cache = Mutex::new(LoudnessCache::in_memory());
        let dur = Duration::from_secs(180);

        // 1. Seek to outro (start_ms = 160_000 > 2_000), played 20 s to EOF: MUST NOT poison cache!
        assert!(!record_measurement_if_eligible(
            &cache,
            "seeked-outro",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -31.0,
            0.12,
            Duration::from_secs(160),
            20.0,
            dur,
            true,
            false,
        ));
        assert!(!lock(&cache).contains("seeked-outro"));

        // 2. Short skip from beginning (start = 0, played 30 s / 180 s = 16.7% < 90%): MUST NOT save!
        assert!(!record_measurement_if_eligible(
            &cache,
            "short-skip",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -22.0,
            0.4,
            Duration::ZERO,
            30.0,
            dur,
            false,
            false,
        ));
        assert!(!lock(&cache).contains("short-skip"));

        // 3. Track with Apple iTunNORM Sound Check, played 92% without reaching EOF: MUST NOT overwrite!
        assert!(!record_measurement_if_eligible(
            &cache,
            "has-sc",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -18.0,
            0.7,
            Duration::ZERO,
            165.6,
            dur,
            false,
            true,
        ));
        assert!(!lock(&cache).contains("has-sc"));

        // 4. Full play from start <= 2 s covering >= 90% of duration: DOES save!
        assert!(record_measurement_if_eligible(
            &cache,
            "full-play",
            Mix::Stereo,
            ChannelLayout::Stereo,
            -14.2,
            0.95,
            Duration::from_millis(1_500),
            175.0,
            dur,
            true,
            true,
        ));
        assert_eq!(lock(&cache).get("full-play"), Some((-14.2, 0.95)));

        // 5. CompletedMeasurement from a seeked Track A during seamless transition: MUST NOT poison cache!
        let seeked_completed = lyra_audio::CompletedMeasurement {
            track_id: "seamless-seeked".into(),
            integrated_lufs: -29.0,
            peak: 0.15,
            measured_secs: 15.0,
            mix: Mix::Stereo,
            layout: ChannelLayout::Stereo,
            has_sound_check: false,
            start_offset: Duration::from_secs(165),
            duration: Some(dur),
            complete: true,
        };
        assert!(!record_completed_if_eligible(&cache, &seeked_completed));
        assert!(!lock(&cache).contains("seamless-seeked"));

        // 6. CompletedMeasurement from a full play during seamless transition: DOES save!
        let full_completed = lyra_audio::CompletedMeasurement {
            track_id: "seamless-full".into(),
            integrated_lufs: -13.5,
            peak: 0.97,
            measured_secs: 179.0,
            mix: Mix::Stereo,
            layout: ChannelLayout::Stereo,
            has_sound_check: false,
            start_offset: Duration::ZERO,
            duration: Some(dur),
            complete: true,
        };
        assert!(record_completed_if_eligible(&cache, &full_completed));
        assert_eq!(lock(&cache).get("seamless-full"), Some((-13.5, 0.97)));
        assert!(lock(&cache).is_complete("seamless-full"));
    }

    #[test]
    fn promoted_library_file_survives_prefetch_generation_bump_and_stops_on_cancel() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };

        // Build a valid 384 KiB stereo 16-bit PCM WAV (2 seconds at 48 kHz) so Symphonia's
        // 64 KiB MediaSourceStream must issue multiple post-promotion LibraryReader::read() calls.
        let rate: u32 = 48_000;
        let frames: usize = rate as usize * 2;
        let data_bytes = (frames * 4) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = ((i as i32 * 97) % 16_000) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let wav = Arc::new(wav);

        // Local HTTP range server serving the WAV file to LibraryReader.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/upload.wav", listener.local_addr().unwrap());
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_flag = stop_server.clone();
        let wav_srv = wav.clone();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let total = wav_srv.len();
            while !stop_flag.load(Ordering::Acquire) {
                let Ok((mut socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                // On Windows it takes after the listener.
                let _ = socket.set_nonblocking(false);
                let _ = socket.set_read_timeout(Some(PROMPT));
                let headers: Vec<String> = BufReader::new(&socket)
                    .lines()
                    .map_while(std::result::Result::ok)
                    .take_while(|l| !l.is_empty())
                    .collect();
                let range = headers.iter().find_map(|h| {
                    let (k, v) = h.split_once(':')?;
                    if !k.eq_ignore_ascii_case("range") {
                        return None;
                    }
                    let spec = v.trim().strip_prefix("bytes=")?;
                    let (a, b) = spec.split_once('-')?;
                    let start: usize = a.parse().ok()?;
                    let end: usize = b.parse().ok().unwrap_or(total - 1).min(total - 1);
                    Some((start, end))
                });
                if let Some((start, end)) = range {
                    let body = &wav_srv[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes());
                    let _ = socket.write_all(body);
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(hdr.as_bytes());
                    let _ = socket.write_all(&wav_srv);
                }
            }
        });

        let mut pb = playback();
        pb.agent = lyra_stream::Agent::new_with_defaults();
        let mut upload = resolved_track();
        upload.song.id = "i.StreamedUpload".into();
        upload.variant = Selected::File { url };
        upload.media = None;

        let mut current_decoder = Decoder::open(fixture_m4a()).unwrap();
        let prebuf = Prebuffer {
            resolver: pb.resolver(),
            fairplay: None,
            live: Arc::new(Mutex::new(Live {
                want: Want::Aac,
                quality: StreamQuality::default(),
                renditions: Renditions::new(HIGH_PREF, Want::Aac, upload.clone()),
                download: None,
            })),
            decoded: current_decoder.handoff(),
            cancels: Arc::default(),
            remaining: Duration::from_secs(2),
            offset: Duration::ZERO,
            duration: Duration::from_secs(2),
            current_meta: TrackMeta::default(),
            settings: Arc::default(),
            loudness_cache: Arc::default(),
            loudness_saver: Arc::default(),
            bridge: None,
        };

        let generation = lock(&prebuf.resolver.resolved).generation;
        let mut promoted = prebuf
            .promote_library_file(
                generation,
                "i.StreamedUpload",
                HIGH_PREF,
                upload,
                Duration::from_secs(2),
            )
            .expect("streamed upload promotes cleanly");

        // Simulate post-promotion `prefetch()` bumping generation!
        lock(&prebuf.resolver.resolved).generation += 1;

        // Decode >1.0 second (>192 KiB, spanning multiple MediaSourceStream refills & HTTP ranges):
        // bumping `generation` MUST NOT cancel the promoted upload reader!
        let mut decoded_frames = 0usize;
        while decoded_frames < rate as usize {
            let block = promoted
                .decoder
                .next_block()
                .expect("generation bump must NOT cancel promoted library reader")
                .expect("more PCM blocks expected");
            decoded_frames += block.len() / 2;
        }
        assert!(decoded_frames >= rate as usize);

        // Now cancel `b_cancels`: subsequent reads past the buffered chunk MUST fail cleanly!
        promoted.cancels.cancel();
        let mut hit_cancel = false;
        while let Some(res) = promoted.decoder.next_block().transpose() {
            if res.is_err() {
                hit_cancel = true;
                break;
            }
        }
        assert!(
            hit_cancel,
            "cancelling b_cancels MUST cancel subsequent reads"
        );

        stop_server.store(true, Ordering::Release);
        let _ = server.join();
    }

    #[test]
    fn reverse_order_bit_perfect_requests_cannot_supersede_a_newer_disable() {
        let pb = Arc::new(playback());
        let normal = HIRES_PREF;
        let bit_perfect = HIRES_PREF.with_bit_perfect(true);
        let track = song();
        let seed = |pb: &NativePlayback| {
            let mut cache = lock(&pb.resolved);
            cache
                .tracks
                .insert((track.id.clone(), normal), resolved_track());
            cache
                .tracks
                .insert((track.id.clone(), bit_perfect), resolved_track());
        };
        let state_bit_perfect = |pb: &NativePlayback| match &*lock(&pb.state) {
            PlaybackState::Active(c) => Some(c.is_bit_perfect()),
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => {
                Some(o.renditions.request.bit_perfect)
            }
            PlaybackState::Idle | PlaybackState::Resolving { .. } => None,
        };

        // 1. Reverse worker order: disable (seq 2) runs first, stale enable (seq 1) runs second.
        seed(&pb);
        pb.play_for(2, &track, normal, END, false).unwrap();
        let track_gen = pb.track_gen.load(Ordering::Acquire);
        assert_eq!(state_bit_perfect(&pb), Some(false));
        pb.play_for(1, &track, bit_perfect, END, true).unwrap();
        assert_eq!(pb.track_gen.load(Ordering::Acquire), track_gen);
        assert_eq!(state_bit_perfect(&pb), Some(false));

        // 2. UI announces seq 4 before stale enable (seq 3) runs; seq 3 is skipped, seq 4 applies.
        seed(&pb);
        pb.supersede_before(4);
        pb.play_for(3, &track, bit_perfect, END, false).unwrap();
        assert_eq!(pb.track_gen.load(Ordering::Acquire), track_gen);
        assert_eq!(state_bit_perfect(&pb), Some(false));
        pb.play_for(4, &track, normal, END, false).unwrap();
        assert_eq!(pb.track_gen.load(Ordering::Acquire), track_gen + 1);
        assert_eq!(state_bit_perfect(&pb), Some(false));

        // 3. An in-flight enable (seq 5) aborts immediately when seq 6 is announced.
        pb.forget_resolved();
        let (resolve, gate) = gated_resolve();
        let p = pb.clone();
        let t = track.clone();
        let worker = thread::spawn(move || {
            p.start(
                Some(5),
                &t,
                bit_perfect,
                END,
                false,
                move |_, id, pref, _| resolve(id, pref),
            )
        });
        gate.started.recv_timeout(PROMPT).expect("resolve started");
        pb.supersede_before(6);
        assert!(worker.join().unwrap().is_ok());
        gate.finish();
        seed(&pb);
        pb.play_for(6, &track, normal, END, false).unwrap();
        assert_eq!(state_bit_perfect(&pb), Some(false));

        // 4. Stale enable (seq 7) cannot undo stop (seq 8); stale stop (seq 9) cannot undo play (seq 10).
        seed(&pb);
        pb.stop_for(8).unwrap();
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);
        pb.play_for(7, &track, bit_perfect, END, false).unwrap();
        assert_eq!(pb.status().unwrap().state, PlayerState::Idle);

        seed(&pb);
        pb.play_for(10, &track, normal, END, false).unwrap();
        assert_eq!(state_bit_perfect(&pb), Some(false));
        pb.stop_for(9).unwrap();
        assert_eq!(state_bit_perfect(&pb), Some(false));
    }

    #[test]
    fn late_transport_commands_change_nothing() {
        let pb = playback();
        let track = song();
        let play = |seq| {
            let found = (track.id.clone(), LOSSLESS_PREF);
            lock(&pb.resolved).tracks.insert(found, resolved_track());
            pb.play_for(seq, &track, LOSSLESS_PREF, END, true).unwrap();
        };
        let state = || pb.status().unwrap().state;
        play(1);
        assert_eq!(state(), PlayerState::Ended);

        // Play, then Pause, whose worker runs first.
        let play_pressed = pb.want_paused(false);
        let pause_pressed = pb.want_paused(true);
        pb.pause_for(pause_pressed).unwrap();
        pb.resume_for(play_pressed, true).unwrap();
        assert_eq!(state(), PlayerState::Paused);
        // The other way round. Until Play is carried out the output stays silent, so that it
        // cannot start and be lost before that.
        let play_pressed = pb.want_paused(false);
        assert!(pb.hold.load(Ordering::Acquire));
        pb.resume_for(play_pressed, true).unwrap();
        assert!(!pb.hold.load(Ordering::Acquire));
        pb.pause_for(pause_pressed).unwrap();
        assert_eq!(state(), PlayerState::Ended);

        // The output is lost, which pauses the player. No earlier worker goes on elsewhere, nor
        // takes the place of the one for the next Play.
        lock(&pb.state).set_paused(true);
        pb.resume_for(play_pressed, true).unwrap();
        let pressed_again = pb.want_paused(false);
        pb.resume_for(play_pressed, false).unwrap();
        assert_eq!(state(), PlayerState::Paused);
        pb.resume_for(pressed_again, true).unwrap();
        assert_eq!(state(), PlayerState::Ended);

        // A seek and a pause that overtake the play they are for.
        pb.supersede_before(2);
        let pause_pressed = pb.want_paused(true);
        assert_eq!(state(), PlayerState::Idle, "the song before is not shown");
        pb.seek(0).unwrap();
        assert!(matches!(&*lock(&pb.state), PlaybackState::Ended(_)));
        pb.pause_for(pause_pressed).unwrap();
        play(2);
        assert_st(&pb, PlayerState::Paused, 120);
        // A Play pressed for the song before.
        let play_pressed = pb.want_paused(false);
        play(3);
        lock(&pb.state).set_paused(true);
        pb.resume_for(play_pressed, true).unwrap();
        assert_eq!(state(), PlayerState::Paused);
        // Nothing to seek in, and no play on its way.
        pb.stop_for(4).unwrap();
        assert!(pb.seek(0).is_err());
    }
}
