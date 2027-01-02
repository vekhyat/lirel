//! Native stereo playback. Decoding and PipeWire each have their own worker.
//! No Apple account, playback service, or desktop event loop is required.
#![cfg_attr(unix, forbid(unsafe_code))]
// Windows' audio interface is COM, which has no safe form. Only the two modules that use it may.
#![cfg_attr(windows, deny(unsafe_code))]

pub mod automix;
mod decode;
#[cfg_attr(windows, path = "devices_windows.rs", allow(unsafe_code))]
mod devices;
mod eac3;
mod eq;
mod fade;
pub mod loudness;
pub mod mixer;
mod output;
mod overlap;
#[cfg(unix)]
mod rates;
mod resample;
pub mod sing_along;
mod volume;

pub use automix::{AutoMixPlan, IntroAnalysis, OutroAnalysis, TempoEstimate};
pub use decode::{Block, Decoder, Format, Handoff, Mix, PacketSource};
pub use devices::{DeviceKind, OutputDevice, output_devices, output_devices_cached};
pub use eac3::ChannelLayout;
pub(crate) use eq::PreparedEqualizer;
pub use eq::{EqFilter, Equalizer};
pub use loudness::{
    GainNormalizer, Loudness, LoudnessMatch, LoudnessMeter, compute_gain_db, compute_match_gain_db,
};
pub use lyra_core::{Blend, EQ_BANDS_HZ, LoudnessSettings, SingAlongSettings, TransitionMode};
pub use mixer::{BassSwapFilter, MixedOverlap, equal_power_gains, mix_overlap, soft_clip_to_i32};
pub use sing_along::VocalReducer;
pub use volume::volume_gain;

impl<D: lyra_stream::SampleDecryptor + Send> PacketSource for lyra_stream::stream::AudioStream<D> {
    fn next_packet(
        &mut self,
    ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(lyra_stream::stream::AudioStream::next_packet(self)?)
    }

    fn discard_frames(&self) -> u64 {
        lyra_stream::stream::AudioStream::discard_frames(self)
    }
}

impl Decoder {
    /// Decode a decrypted Apple Music stream (ALAC, AAC, or a Dolby mix in stereo).
    pub fn apple<D: lyra_stream::SampleDecryptor + Send + 'static>(
        stream: lyra_stream::stream::AudioStream<D>,
    ) -> Result<Self> {
        Self::apple_with_layout(stream, ChannelLayout::Stereo)
    }

    /// Decode a decrypted Apple Music stream, rendering Dolby Atmos (`ec-3`) and
    /// Dolby Audio (`ac-3`) to `layout`. Pre-rendered binaural AAC-LC keeps its
    /// own [`Mix`] identity for Sound Check.
    pub fn apple_with_layout<D: lyra_stream::SampleDecryptor + Send + 'static>(
        stream: lyra_stream::stream::AudioStream<D>,
        layout: ChannelLayout,
    ) -> Result<Self> {
        let config = stream.init().codec_config.clone();
        let binaural = stream.is_binaural();
        match stream.codec() {
            lyra_stream::stream::Codec::Atmos => Decoder::eac3(&config, layout, Box::new(stream)),
            lyra_stream::stream::Codec::DolbyAudio => {
                Decoder::ac3(&config, layout, Box::new(stream))
            }
            lyra_stream::stream::Codec::Alac => Decoder::alac(&config, Box::new(stream)),
            lyra_stream::stream::Codec::Aac if binaural => {
                Decoder::aac_binaural(&config, Box::new(stream))
            }
            lyra_stream::stream::Codec::Aac => Decoder::aac(&config, Box::new(stream)),
        }
    }

    /// Decodes a file from the user's library, from `start`.
    pub fn library(
        reader: lyra_stream::library::LibraryReader,
        start: std::time::Duration,
    ) -> Result<Self> {
        let source = LibrarySource {
            reader,
            start: Vec::new(),
            at: 0,
        };
        Decoder::media(Box::new(source), start, true).map_err(|e| match e {
            Error::Decode(symphonia::core::errors::Error::IoError(e)) => Error::Io(e),
            other => other,
        })
    }
}

/// A library file as the demuxer reads it. Finding out what the file is takes several passes over
/// its start, and a seek of the reader is another request, so the start is kept.
struct LibrarySource {
    reader: lyra_stream::library::LibraryReader,
    start: Vec<u8>,
    at: u64,
}

const KEPT_START: usize = 64 << 10;

impl std::io::Read for LibrarySource {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let kept = self.start.len() as u64;
        let n = if self.at < kept {
            (&self.start[self.at as usize..]).read(out)?
        } else {
            std::io::Seek::seek(&mut self.reader, std::io::SeekFrom::Start(self.at))?;
            let n = self.reader.read(out)?;
            if self.at == kept {
                let room = KEPT_START - self.start.len();
                self.start.extend_from_slice(&out[..n.min(room)]);
            }
            n
        };
        self.at += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for LibrarySource {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.at = match to {
            std::io::SeekFrom::Start(at) => Some(at),
            std::io::SeekFrom::End(by) => self.reader.file_len().checked_add_signed(by),
            std::io::SeekFrom::Current(by) => self.at.checked_add_signed(by),
        }
        .ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

impl symphonia::core::io::MediaSource for LibrarySource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.reader.file_len())
    }
}

use automix::plan::{Decision, MixPlan};
use lyra_core::SongAnalysis;
use overlap::{Overlap, Overlaps};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("file: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Decode(#[from] symphonia::core::errors::Error),
    #[error("eac3: {0}")]
    Eac3(String),
    #[error("unsupported source: {0}")]
    Source(&'static str),
    #[cfg(unix)]
    #[error("PipeWire: {0}")]
    PipeWire(#[from] pipewire::Error),
    #[error("output: {0}")]
    Output(String),
    #[error("audio worker panicked")]
    Worker,
    /// The [`PacketSource`] failed (network, decryption, container).
    #[error("stream: {0}")]
    Stream(Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn frames_time(frames: u64, rate: u32) -> std::time::Duration {
    let nanos = u128::from(frames) * 1_000_000_000 / u128::from(rate.max(1));
    std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// What bit-perfect players have in common from when the user starts one until they start another.
/// It plays at full level, so what follows by itself must neither move to other speakers nor
/// start again after the output was lost or refused.
#[derive(Debug, Clone, Default)]
pub struct BitPerfectSession(Arc<Mutex<Session>>);

#[derive(Debug, Default)]
struct Session {
    /// Where the first player went.
    device: Option<String>,
    /// Why nothing plays there anymore.
    ended: Option<String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl BitPerfectSession {
    /// The session's device, which is `find`'s if there is none yet.
    fn device(&self, find: impl FnOnce() -> Result<String>) -> Result<String> {
        let mut session = lock(&self.0);
        if let Some(why) = &session.ended {
            return Err(Error::Output(why.clone()));
        }
        if let Some(id) = &session.device {
            return Ok(id.clone());
        }
        Ok(session.device.insert(find()?).clone())
    }

    /// The device it plays on: from when a player opened one until it is lost or refused.
    pub fn current(&self) -> Option<String> {
        let session = lock(&self.0);
        session.device.clone().filter(|_| session.ended.is_none())
    }

    /// Whether that device was unplugged. A paused player has let go of it and cannot tell.
    pub fn device_gone(&self) -> bool {
        #[cfg(windows)]
        return self.current().is_some_and(|id| !devices::is_active(&id));
        #[cfg(not(windows))]
        false
    }

    /// Whether its output was lost or refused, so that only a new session plays again.
    pub fn has_ended(&self) -> bool {
        lock(&self.0).ended.is_some()
    }

    fn end(&self, why: String) {
        lock(&self.0).ended.get_or_insert(why);
    }

    /// Ends the session because of `err`, which becomes an output error whatever it was: after any
    /// other one, the app opens the song again by itself.
    fn refuse(&self, err: Error) -> Error {
        let why = match err {
            Error::Output(why) => why,
            err => err.to_string(),
        };
        self.end(why.clone());
        Error::Output(why)
    }
}

/// The request a player was opened for. The player follows what its caller announces here before
/// anyone gets to call [`Player::stop`] or [`Player::pause`], also while it has yet to start.
#[derive(Debug, Clone, Default)]
pub struct Request {
    newest: Arc<AtomicU64>,
    own: u64,
    hold: Arc<AtomicBool>,
}

impl Request {
    /// Stops for good once `newest` is past `own`, and stays paused during `hold`.
    pub fn new(newest: Arc<AtomicU64>, own: u64, hold: Arc<AtomicBool>) -> Self {
        Self { newest, own, hold }
    }

    fn is_superseded(&self) -> bool {
        self.newest.load(Ordering::Acquire) > self.own
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    /// The default never stops or pauses the player.
    pub request: Request,
    /// PipeWire node name ([`OutputDevice::node_name`]) or object serial.
    /// None follows the system default throughout playback.
    pub target: Option<String>,
    /// Shared by the players that follow each other in bit-perfect mode.
    pub session: BitPerfectSession,
    /// Request an exclusive link. Implies `strict_rate`. Neither this nor matching
    /// rates proves bit identity.
    pub exclusive: bool,
    /// Disable PipeWire stream resampling and fail if the graph clock rate differs
    /// from the source rate. When false (the default), the stream still requests
    /// the native `node.rate` so capable sinks switch cleanly without resampling,
    /// while fixed-rate devices (e.g. 48 kHz laptop speakers) or shared sinks fall
    /// back to resampling instead of refusing playback.
    pub strict_rate: bool,
    /// Leave the rate of the PipeWire graph as it is, for a short sound of the app.
    pub keeps_rate: bool,
    /// Send decoded PCM at its native rate and precision, without software gain and
    /// effects. Windows only, and implies `exclusive`.
    pub bit_perfect: bool,
    /// Initial volume slider position, 0.0..=1.0 (see [`volume_gain`]).
    /// 1.0, the default, leaves samples untouched.
    pub volume: f32,
    /// Initial equalizer. None, the default, is an exact bypass.
    pub equalizer: Option<Equalizer>,
    /// Initial Sound Check / loudness normalisation settings.
    pub loudness_norm: LoudnessSettings,
    /// Known loudness of the starting track (from cache or `iTunNORM`), if any.
    pub loudness: Option<Loudness>,
    /// Fixed level match of the starting rendition, applied only when Sound Check is off.
    pub loudness_match: Option<LoudnessMatch>,
    /// Initial Sing-Along real-time vocal reduction settings.
    pub sing_along: SingAlongSettings,
    /// For 5.1 output: label the surround pair `RL`/`RR` instead of `SL`/`SR`
    /// to match standard Linux ALSA/PipeWire `surround51` sinks.
    pub surround_rear_51: bool,
    /// Initial playback start offset inside the opening track (used to tag loudness measurements
    /// so seeks/partial snippets never poison persistent Sound Check caches).
    pub start_offset: Duration,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            request: Request::default(),
            target: None,
            session: BitPerfectSession::default(),
            exclusive: false,
            strict_rate: false,
            keeps_rate: false,
            bit_perfect: false,
            volume: 1.0,
            equalizer: None,
            loudness_norm: LoudnessSettings::default(),
            loudness: None,
            loudness_match: None,
            sing_along: SingAlongSettings::default(),
            surround_rear_51: true,
            start_offset: Duration::ZERO,
        }
    }
}

impl Output {
    fn without_processing(mut self) -> Self {
        if self.bit_perfect {
            self.exclusive = true;
            self.strict_rate = true;
            self.volume = 1.0;
            self.equalizer = None;
            self.loudness_norm = LoudnessSettings::default();
            self.loudness = None;
            self.loudness_match = None;
            self.sing_along = SingAlongSettings::default();
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerState {
    /// Buffering and connecting; nothing has reached PipeWire yet.
    Starting,
    Playing,
    /// Paused by the user or because the playing output disappeared.
    Paused,
    /// The workers ended without error: the track drained to the device, or
    /// [`Player::stop`] was called.
    Finished,
    Failed(String),
}

const RUNNING: u8 = 0;
const FINISHED: u8 = 1;
const FAILED: u8 = 2;

/// A prepared next track queued onto an active [`Player`] for gapless, crossfade,
/// or AutoMix playback.
pub struct QueuedTrack {
    pub track_id: String,
    pub decoder: Decoder,
    pub mode: TransitionMode,
    /// True when this track is the sequential next song on the same album.
    pub same_album: bool,
    /// Known total duration of the next track, if available.
    pub duration: Option<Duration>,
    /// Known loudness of this track (from cache or `iTunNORM`), if any.
    pub loudness: Option<Loudness>,
    /// Apple's analysis of the playing song and of this one, for AutoMix. Without it the
    /// transition is planned from the last and first seconds of audio.
    pub analyses: Option<(Arc<SongAnalysis>, Arc<SongAnalysis>)>,
}

/// How a queued track joins on to the playing one.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Join {
    /// Right behind its last frame.
    Gapless,
    /// Over its last frames, this many at most.
    Tail(usize),
    /// Where Apple's analysis of both songs says.
    Planned(MixPlan),
}

/// A queued track, and how it joins once that is decided.
struct Queued {
    track: QueuedTrack,
    planned: Option<Decision>,
    rate_match_failed: bool,
}

impl Queued {
    /// `position` is how far into the playing song the decode thread is, in seconds.
    fn join(
        &mut self,
        rate: u32,
        channels: u8,
        position: f64,
        match_rates: bool,
        allow_planned: bool,
    ) -> Join {
        let format = self.track.decoder.format();
        let mode = self.track.mode;
        let same_album = self.track.same_album;
        let has_analyses = self.track.analyses.is_some();
        let secs = mixer::lookahead_secs(
            mode,
            same_album,
            rate,
            format.rate,
            channels,
            format.channels,
        );
        if secs == 0.0 {
            return Join::Gapless;
        }
        if mode == TransitionMode::AutoMix && has_analyses {
            if self.planned.is_none()
                && let Some((from, to)) = &self.track.analyses
            {
                let decision = automix::plan::decide(from, to, position, false);
                self.planned = Some(decision);
            }
            let plan = match self.planned.as_ref() {
                Some(Decision::LeaveWhole) => return Join::Gapless,
                Some(Decision::Mix(plan)) => Some(plan.clone()),
                _ => None,
            };
            if let Some(plan) = plan {
                // Planned overlaps require a matching channel layout. Mixed-rate
                // plans also need rate matching; exclusive and bit-perfect output
                // degrade them to gapless before any tail or intro is touched.
                if !allow_planned
                    || format.channels != channels
                    || (format.rate != rate && !match_rates)
                {
                    return Join::Gapless;
                }
                return Join::Planned(plan);
            }
        }
        if mode == TransitionMode::AutoMix && self.rate_match_failed {
            return Join::Gapless;
        }
        Join::Tail((secs * f64::from(rate)).round() as usize)
    }
}

/// Completed online EBU R128 loudness measurement for a track that finished decoding
/// during seamless playback.
#[derive(Clone, Debug, PartialEq)]
pub struct CompletedMeasurement {
    /// The same meter covered this rendition from the beginning through natural EOF.
    pub complete: bool,
    pub track_id: String,
    pub integrated_lufs: f32,
    pub peak: f32,
    pub measured_secs: f32,
    /// The mix that has this level.
    pub mix: Mix,
    /// The channel layout that mix was rendered to.
    pub layout: ChannelLayout,
    /// Whether the measured source carried Apple `iTunNORM` Sound Check metadata.
    pub has_sound_check: bool,
    /// Where playback started inside this track (non-zero on seeks).
    pub start_offset: Duration,
    /// Known total duration of this track, if available.
    pub duration: Option<Duration>,
}

/// What the online EBU R128 meter read so far for the audible track.
#[derive(Clone, Copy, Debug)]
pub struct LiveMeasurement {
    pub integrated_lufs: f32,
    pub peak: f32,
    pub measured_secs: f32,
    /// The mix that has this level.
    pub mix: Mix,
    /// The channel layout this mix is rendered to.
    pub layout: ChannelLayout,
    /// Whether the measured source carries Apple `iTunNORM` Sound Check metadata.
    pub has_sound_check: bool,
    /// Whether this reading came from a rendition resampled to another output rate.
    pub(crate) rate_matched: bool,
}

impl LiveMeasurement {
    /// Whether this reading came from a rendition resampled to another output rate.
    /// Such readings may guide live leveling but must not enter the native track cache.
    pub fn rate_matched(&self) -> bool {
        self.rate_matched
    }
}

/// The mix and render source of an online loudness measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MeasurementMeta {
    pub mix: Mix,
    pub layout: ChannelLayout,
    pub has_sound_check: bool,
    /// True when the measured audio came from a rate-matched rendition.
    pub rate_matched: bool,
}

/// Audible track transition point inside the current PipeWire format segment.
pub(crate) struct TrackBoundary {
    /// Segment frame count at which Track B becomes the active track.
    pub at_frame: u64,
    /// Elapsed position inside Track B at `at_frame` (zero for gapless;
    /// overlap midpoint + intro skip for crossfade/AutoMix).
    pub b_offset: Duration,
    pub track_id: String,
    pub format: Format,
    pub duration: Option<Duration>,
    /// Track B's known loudness (or `None` to rely on online adaptive measurement).
    pub loudness: Option<Loudness>,
    /// Track B's fixed level match when Sound Check is off.
    pub loudness_match: Option<LoudnessMatch>,
}

type MixChange = (
    u64,
    Option<Loudness>,
    Mix,
    ChannelLayout,
    Option<LoudnessMatch>,
);

struct TrackClock {
    track_id: Option<String>,
    format: Format,
    duration: Option<Duration>,
    /// Audio played for the active track before `segment_start_frame` (across rate changes
    /// or before a crossfade flip point).
    played_before: Duration,
    /// Segment frame count corresponding to `played_before`.
    segment_start_frame: u64,
    /// Pending audible track boundaries in monotonic `at_frame` order.
    boundaries: VecDeque<TrackBoundary>,
    /// Segment frame at which the song goes on in another mix or render layout, with
    /// what [`Controls::change_mix`] takes. The next song is only queued behind it.
    mix_change: Option<MixChange>,
    /// Mixed overlaps in this segment that have not finished playing.
    overlaps: Overlaps,
}

impl TrackClock {
    /// The segment frame of the next change of mix or track, `u64::MAX` without one.
    fn next_change(&self) -> u64 {
        let track = self.boundaries.front().map(|b| b.at_frame);
        self.mix_change
            .map(|(at_frame, ..)| at_frame)
            .or(track)
            .unwrap_or(u64::MAX)
    }
}

/// Shared between the handle, the PipeWire thread and the decode thread.
/// Locks for settings, track transitions, and disconnects are only taken off the realtime thread.
struct Controls {
    bit_perfect: bool,
    /// Whether processed transitions may convert an incoming track's sample
    /// rate. Same-rate overlaps remain available on exclusive output;
    /// bit-perfect bypasses all transitions.
    match_rates: bool,
    request: Request,
    paused: AtomicBool,
    disconnected: Mutex<Option<String>>,
    notify: Box<dyn Fn() + Send + Sync>,
    stopped: AtomicBool,
    waiting: AtomicBool,
    /// Written by the realtime callback as it plays.
    in_flight: Arc<InFlight>,
    /// f32 bits of the volume slider.
    volume: AtomicU32,
    equalizer: Mutex<Option<Equalizer>>,
    equalizer_version: AtomicU64,
    loudness_norm: Mutex<LoudnessSettings>,
    /// Known loudness of the active track (from cache or `iTunNORM`), or `None` when measuring
    /// online.
    loudness: Mutex<Option<Loudness>>,
    /// Fixed level match of the active rendition, applied only when Sound Check is off.
    loudness_match: Mutex<Option<LoudnessMatch>>,
    /// Conservative online adaptive gain in dB used when `loudness` is `None`.
    adaptive_gain_db: Mutex<f32>,
    loudness_version: AtomicU64,
    sing_along: Mutex<SingAlongSettings>,
    sing_along_version: AtomicU64,
    /// True when Sing-Along is enabled by the user yet bypassed by the audio engine (mono or unsupported layout).
    sing_along_bypassed: Arc<AtomicBool>,
    /// Latest online EBU R128 measurement for the currently audible track.
    measured: Mutex<Option<LiveMeasurement>>,
    /// Staged online measurements for upcoming tracks decoded ahead in the ring buffer (keyed by track_gen).
    staged_measurements: Mutex<HashMap<u64, LiveMeasurement>>,
    /// Finalized measurements for tracks that completed via seamless transitions.
    completed_measurements: Mutex<Vec<CompletedMeasurement>>,
    outcome: AtomicU8,
    failure: Mutex<Option<String>>,
    /// Active track identity, format, duration, and segment-relative clock.
    clock: Mutex<TrackClock>,
    /// Lock-free frame where a mixed overlap next starts or ends (`u64::MAX` when none).
    overlap_edge: AtomicU64,
    /// Lock-free earliest pending boundary frame (`u64::MAX` when none).
    next_boundary_frame: AtomicU64,
    /// Number of audible track transitions completed on this player.
    transitions: AtomicU64,
    /// Fast lock-free flag indicating whether `next_track` holds a queued track.
    has_next: AtomicBool,
    /// Prepared next track awaiting transition at Track A's tail.
    next_track: Mutex<Option<Queued>>,
    /// The rate `submitted` counts at.
    rate: AtomicU32,
    /// PipeWire main-loop wakeup channel for instant control response (stop/pause/volume/EQ).
    #[cfg(unix)]
    wake_tx: Mutex<Option<pipewire::channel::Sender<()>>>,
    #[cfg(windows)]
    wake_tx: Mutex<Option<output::Waker>>,
    /// Active decode thread, unparked on resume/stop/queue changes instead of waiting out a park timeout.
    decode_thread: Mutex<Option<thread::Thread>>,
}

/// What the output was given to play, and how much of that is still on its way to the speakers.
/// Bluetooth takes a few hundred milliseconds.
struct InFlight {
    start: Instant,
    /// Odd while the fields below are being written, so that nobody reads half of it.
    version: AtomicU64,
    /// Source frames handed over since the output opened at its rate.
    submitted: AtomicU64,
    /// The nanoseconds of a [`Pending`].
    pending: [AtomicU64; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pending {
    /// When the newest sound comes out, since `InFlight::start`.
    lands_at: Duration,
    /// When the last sound before the latest silence comes out.
    silent_from: Duration,
    /// Sound handed over since that silence.
    since_silence: Duration,
}

impl Pending {
    /// How much sound has not come out by `now`, without the silence in it.
    fn length(self, now: Duration) -> Duration {
        let before_silence = self.silent_from.saturating_sub(now);
        self.lands_at
            .saturating_sub(now)
            .min(before_silence + self.since_silence)
    }
}

impl Default for InFlight {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            version: AtomicU64::new(0),
            submitted: AtomicU64::new(0),
            pending: Default::default(),
        }
    }
}

impl InFlight {
    /// Hands over `frames` of this `length`. The last of them comes out in `delay`.
    fn add(&self, frames: u64, length: Duration, delay: Duration) {
        let (_, old) = self.read();
        let new = Pending {
            lands_at: self.start.elapsed() + delay,
            since_silence: old.since_silence + length,
            ..old
        };
        self.write(frames, new);
    }

    /// Silence follows what was handed over so far. An earlier silence that is still on its way
    /// is left out, so that the position never goes back.
    fn add_silence(&self) {
        let (_, old) = self.read();
        let now = self.start.elapsed();
        let new = Pending {
            silent_from: now + old.length(now),
            since_silence: Duration::ZERO,
            ..old
        };
        self.write(0, new);
    }

    /// The frames handed over, and how much sound has not come out yet.
    fn snapshot(&self) -> (u64, Duration) {
        let (submitted, pending) = self.read();
        (submitted, pending.length(self.start.elapsed()))
    }

    /// Only one thread hands over audio at a time, so this needs no lock and never waits.
    fn write(&self, frames: u64, pending: Pending) {
        let version = self.version.load(Ordering::Relaxed);
        self.version.store(version + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.submitted.fetch_add(frames, Ordering::Release);
        let times = [pending.lands_at, pending.silent_from, pending.since_silence];
        for (nanos, time) in self.pending.iter().zip(times) {
            nanos.store(time.as_nanos() as u64, Ordering::Relaxed);
        }
        self.version.store(version + 2, Ordering::Release);
    }

    fn read(&self) -> (u64, Pending) {
        loop {
            let version = self.version.load(Ordering::Acquire);
            let submitted = self.submitted.load(Ordering::Relaxed);
            let [lands_at, silent_from, since_silence] = self
                .pending
                .each_ref()
                .map(|n| Duration::from_nanos(n.load(Ordering::Relaxed)));
            fence(Ordering::Acquire);
            if version.is_multiple_of(2) && version == self.version.load(Ordering::Relaxed) {
                let pending = Pending {
                    lands_at,
                    silent_from,
                    since_silence,
                };
                return (submitted, pending);
            }
            std::hint::spin_loop();
        }
    }
}

impl Controls {
    fn new(
        output: &Output,
        format: Format,
        track_id: Option<String>,
        duration: Option<Duration>,
    ) -> Self {
        Self {
            bit_perfect: output.bit_perfect,
            match_rates: !output.bit_perfect && !output.exclusive,
            request: output.request.clone(),
            paused: AtomicBool::new(false),
            disconnected: Mutex::new(None),
            notify: Box::new(|| {}),
            stopped: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            in_flight: Arc::default(),
            volume: AtomicU32::new(volume::slider(output.volume).unwrap_or(1.0).to_bits()),
            equalizer: Mutex::new(output.equalizer),
            equalizer_version: AtomicU64::new(0),
            loudness_norm: Mutex::new(output.loudness_norm.normalized()),
            loudness: Mutex::new(output.loudness),
            loudness_match: Mutex::new(if output.bit_perfect {
                None
            } else {
                output.loudness_match
            }),
            adaptive_gain_db: Mutex::new(0.0),
            loudness_version: AtomicU64::new(0),
            sing_along: Mutex::new(output.sing_along.normalized()),
            sing_along_version: AtomicU64::new(0),
            sing_along_bypassed: Arc::new(AtomicBool::new(
                output.sing_along.enabled
                    && !VocalReducer::supports_channels(usize::from(format.channels)),
            )),
            measured: Mutex::new(None),
            staged_measurements: Mutex::new(HashMap::new()),
            completed_measurements: Mutex::new(Vec::new()),
            outcome: AtomicU8::new(RUNNING),
            failure: Mutex::new(None),
            clock: Mutex::new(TrackClock {
                track_id,
                format,
                duration,
                played_before: Duration::ZERO,
                segment_start_frame: 0,
                boundaries: VecDeque::new(),
                mix_change: None,
                overlaps: Overlaps::default(),
            }),
            overlap_edge: AtomicU64::new(u64::MAX),
            next_boundary_frame: AtomicU64::new(u64::MAX),
            transitions: AtomicU64::new(0),
            has_next: AtomicBool::new(false),
            next_track: Mutex::new(None),
            rate: AtomicU32::new(format.rate),
            wake_tx: Mutex::new(None),
            decode_thread: Mutex::new(None),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || self.request.is_superseded()
    }

    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire) || self.request.hold.load(Ordering::Acquire)
    }

    pub(crate) fn can_match_rate(&self) -> bool {
        self.match_rates
    }

    pub(crate) fn wake(&self) {
        if let Some(tx) = lock(&self.wake_tx).as_ref() {
            let _ = tx.send(());
        }
        if let Some(t) = lock(&self.decode_thread).as_ref() {
            t.unpark();
        }
    }

    pub(crate) fn push_boundary(&self, boundary: TrackBoundary) {
        {
            let mut clock = lock(&self.clock);
            clock.boundaries.push_back(boundary);
            let next = clock.next_change();
            self.next_boundary_frame.store(next, Ordering::Release);
        }
        // A queued match can turn on fixed gain processing before the boundary is heard.
        self.loudness_version.fetch_add(1, Ordering::Release);
    }

    /// Queues a switch to the song's other mix or render layout, or to another rendition's
    /// level metadata in the same mix and layout.
    pub(crate) fn push_mix_change(
        &self,
        at_frame: u64,
        loudness: Option<Loudness>,
        mix: Mix,
        layout: ChannelLayout,
        loudness_match: Option<LoudnessMatch>,
    ) {
        lock(&self.clock).mix_change = Some((at_frame, loudness, mix, layout, loudness_match));
        self.next_boundary_frame.store(at_frame, Ordering::Release);
        self.loudness_version.fetch_add(1, Ordering::Release);
    }

    /// Goes on with the level of the song's other mix, known or as measured since the switch.
    /// A same-mix, same-layout rendition change keeps a measurement that still describes it.
    pub(crate) fn change_mix(
        &self,
        loudness: Option<Loudness>,
        mix: Mix,
        layout: ChannelLayout,
        loudness_match: Option<LoudnessMatch>,
    ) {
        let measured = lock(&self.measured).filter(|m| m.mix == mix && m.layout == layout);
        self.use_loudness(loudness, measured, loudness_match);
    }

    /// Registers a mixed overlap the decode thread is about to queue in this segment.
    pub(crate) fn push_overlap(&self, overlap: Overlap) {
        let mut clock = lock(&self.clock);
        clock.overlaps.push(overlap);
        let edge = clock.overlaps.next_edge(self.heard());
        self.overlap_edge.store(edge, Ordering::Release);
    }

    /// Called by the output loop with the frames heard. Notifies when an overlap starts or
    /// ends, so the app does not wait for its next poll.
    pub(crate) fn announce_overlap(&self, frames: u64) {
        if frames < self.overlap_edge.load(Ordering::Acquire) {
            return;
        }
        {
            let mut clock = lock(&self.clock);
            let edge = clock.overlaps.next_edge(frames);
            self.overlap_edge.store(edge, Ordering::Release);
        }
        if !self.is_stopped() {
            (self.notify)();
        }
    }

    /// The overlap being heard.
    pub(crate) fn blend(&self) -> Option<Blend> {
        if self.is_stopped() {
            return None;
        }
        // Read under the lock: a new segment restarts the frame count while holding it.
        let clock = lock(&self.clock);
        clock
            .overlaps
            .heard(self.heard(), self.rate.load(Ordering::Acquire))
    }

    /// The frames of this segment that have come out of the speakers.
    pub(crate) fn heard(&self) -> u64 {
        let (frames, pending) = self.in_flight.snapshot();
        let rate = u128::from(self.rate.load(Ordering::Acquire));
        frames.saturating_sub((pending.as_nanos() * rate / 1_000_000_000) as u64)
    }

    /// Advances active track metadata when the frames heard cross any
    /// queued [`TrackBoundary`]. Returns true if at least one transition occurred.
    pub(crate) fn advance_boundaries(&self, frames: u64) -> bool {
        if frames < self.next_boundary_frame.load(Ordering::Acquire) {
            return false;
        }
        let mut flipped = false;
        let mut last_boundary: Option<(u64, Option<Loudness>, Option<LoudnessMatch>)> = None;
        let change = lock(&self.clock)
            .mix_change
            .take_if(|(at_frame, ..)| frames >= *at_frame);
        if let Some((_, loudness, mix, layout, loudness_match)) = change {
            self.change_mix(loudness, mix, layout, loudness_match);
        }
        {
            let mut clock = lock(&self.clock);
            while clock
                .boundaries
                .front()
                .is_some_and(|b| frames >= b.at_frame)
            {
                let b = clock.boundaries.pop_front().expect("checked front");
                clock.track_id = (!b.track_id.is_empty()).then_some(b.track_id);
                clock.format = b.format;
                clock.duration = b.duration;
                clock.played_before = b.b_offset;
                clock.segment_start_frame = b.at_frame;
                let new_gen = self.transitions.fetch_add(1, Ordering::AcqRel) + 1;
                last_boundary = Some((new_gen, b.loudness, b.loudness_match));
                flipped = true;
            }
            let next = clock.next_change();
            self.next_boundary_frame.store(next, Ordering::Release);
        }
        if let Some((new_gen, loudness, loudness_match)) = last_boundary {
            self.activate_track_loudness(new_gen, loudness, loudness_match);
        }
        flipped
    }

    /// Folds the frames played so far into the earlier audio before the output reopens
    /// at `(rate, channels)` for the same active track (quality handoff).
    pub(crate) fn next_segment(&self, rate: u32, channels: u8) {
        let mut flipped = self.advance_boundaries(self.in_flight.submitted.load(Ordering::Acquire));
        let mut last_boundary: Option<(u64, Option<Loudness>, Option<LoudnessMatch>)> = None;
        {
            let mut clock = lock(&self.clock);
            let frames = self.in_flight.submitted.swap(0, Ordering::AcqRel);
            let old = self.rate.swap(rate, Ordering::AcqRel);
            if let Some(last) = clock.boundaries.pop_back() {
                // Segment drained completely: apply any boundary sitting right on the end.
                let count = (clock.boundaries.len() + 1) as u64;
                clock.boundaries.clear();
                clock.track_id = (!last.track_id.is_empty()).then_some(last.track_id);
                clock.format = last.format;
                clock.duration = last.duration;
                clock.played_before =
                    last.b_offset + frames_time(frames.saturating_sub(last.at_frame), old);
                clock.segment_start_frame = 0;
                let new_gen = self.transitions.fetch_add(count, Ordering::AcqRel) + count;
                last_boundary = Some((new_gen, last.loudness, last.loudness_match));
                flipped = true;
            } else {
                let delta = frames.saturating_sub(clock.segment_start_frame);
                clock.played_before += frames_time(delta, old);
                clock.segment_start_frame = 0;
            }
            self.next_boundary_frame.store(u64::MAX, Ordering::Release);
            flipped |= clock.overlaps.clear();
            self.overlap_edge.store(u64::MAX, Ordering::Release);
            clock.format.rate = rate;
            clock.format.channels = channels;
        }
        if let Some((new_gen, loudness, loudness_match)) = last_boundary {
            self.activate_track_loudness(new_gen, loudness, loudness_match);
        }
        if flipped && !self.is_stopped() {
            (self.notify)();
        }
    }

    /// Flips directly to Track B when reopening PipeWire at a different format after
    /// Track A drained cleanly without overlap.
    pub(crate) fn flip_to_next_segment(
        &self,
        track_id: String,
        format: Format,
        duration: Option<Duration>,
        b_offset: Duration,
        loudness: Option<Loudness>,
        loudness_match: Option<LoudnessMatch>,
    ) {
        self.advance_boundaries(self.in_flight.submitted.load(Ordering::Acquire));
        let new_gen = {
            let mut clock = lock(&self.clock);
            self.in_flight.submitted.store(0, Ordering::Release);
            self.rate.store(format.rate, Ordering::Release);
            clock.boundaries.clear();
            clock.mix_change = None;
            self.next_boundary_frame.store(u64::MAX, Ordering::Release);
            clock.overlaps.clear();
            self.overlap_edge.store(u64::MAX, Ordering::Release);
            clock.track_id = (!track_id.is_empty()).then_some(track_id);
            clock.format = format;
            clock.duration = duration;
            clock.played_before = b_offset;
            clock.segment_start_frame = 0;
            self.transitions.fetch_add(1, Ordering::AcqRel) + 1
        };
        self.activate_track_loudness(new_gen, loudness, loudness_match);
        if !self.is_stopped() {
            (self.notify)();
        }
    }

    /// Whether a song change, or the start or end of a blend, is queued up ahead of what is
    /// playing.
    #[cfg(unix)]
    pub(crate) fn has_pending_change(&self) -> bool {
        self.next_boundary_frame.load(Ordering::Acquire) != u64::MAX
            || self.overlap_edge.load(Ordering::Acquire) != u64::MAX
    }

    /// Advances any boundaries that have been heard and returns the monotonic transition count.
    pub(crate) fn transition_seq(&self) -> u64 {
        if self.advance_boundaries(self.heard()) && !self.is_stopped() {
            (self.notify)();
        }
        self.transitions.load(Ordering::Acquire)
    }

    /// Promotes any staged measurement for `new_gen` into active state and updates Sound Check gain.
    fn activate_track_loudness(
        &self,
        new_gen: u64,
        loudness: Option<Loudness>,
        loudness_match: Option<LoudnessMatch>,
    ) {
        let staged = {
            let mut map = lock(&self.staged_measurements);
            map.retain(|&g, _| g >= new_gen);
            map.remove(&new_gen)
        };
        self.use_loudness(loudness, staged, loudness_match);
    }

    fn use_loudness(
        &self,
        loudness: Option<Loudness>,
        measured: Option<LiveMeasurement>,
        loudness_match: Option<LoudnessMatch>,
    ) {
        *lock(&self.measured) = measured;
        *lock(&self.loudness) = loudness;
        // Bit-perfect output never applies a fixed match, even if a rendition carries one.
        *lock(&self.loudness_match) = if self.bit_perfect {
            None
        } else {
            loudness_match
        };
        let adaptive = if loudness.is_some() {
            0.0
        } else if let Some(m) = measured {
            let settings = *lock(&self.loudness_norm);
            Self::adaptive_gain(
                m.integrated_lufs,
                m.peak,
                m.measured_secs,
                settings.target_lufs,
            )
        } else {
            0.0
        };
        *lock(&self.adaptive_gain_db) = adaptive;
        self.loudness_version.fetch_add(1, Ordering::Release);
        self.wake();
    }

    /// How much of the active track has come out of the speakers, across rates.
    fn played(&self) -> Duration {
        let flipped = self.advance_boundaries(self.heard());
        let pos = {
            // A new segment starts the frames over under this lock.
            let clock = lock(&self.clock);
            let rate = self.rate.load(Ordering::Acquire);
            let (frames, pending) = self.in_flight.snapshot();
            let delta = frames.saturating_sub(clock.segment_start_frame);
            (clock.played_before + frames_time(delta, rate)).saturating_sub(pending)
        };
        if flipped && !self.is_stopped() {
            (self.notify)();
        }
        pos
    }

    pub(crate) fn queue_next(&self, mut next: QueuedTrack) {
        next.mode = if self.bit_perfect {
            next.decoder.preserve_pcm();
            TransitionMode::Gapless
        } else {
            next.mode.normalized()
        };
        *lock(&self.next_track) = Some(Queued {
            track: next,
            planned: None,
            rate_match_failed: false,
        });
        self.has_next.store(true, Ordering::Release);
        self.wake();
    }

    pub(crate) fn clear_next(&self) -> bool {
        let removed = lock(&self.next_track).take().is_some();
        self.has_next.store(false, Ordering::Release);
        if removed {
            self.wake();
        }
        removed
    }

    pub(crate) fn set_transition_mode(&self, mode: TransitionMode) {
        if self.bit_perfect {
            return;
        }
        let mode = mode.normalized();
        if let Some(next) = lock(&self.next_track).as_mut() {
            next.track.mode = mode;
            next.planned = None;
            next.rate_match_failed = false;
            self.wake();
        }
    }

    /// How the queued next track joins the playing one, `None` without one. `position` is how far
    /// into the playing song the decode thread is, in seconds.
    pub(crate) fn peek_join(&self, rate: u32, channels: u8, position: f64) -> Option<Join> {
        if !self.has_next.load(Ordering::Acquire) {
            return None;
        }
        let mut slot = lock(&self.next_track);
        Some(slot.as_mut()?.join(
            rate,
            channels,
            position,
            self.match_rates,
            !self.bit_perfect,
        ))
    }

    /// Gives up on a blend whose start has passed, for one over the song's last seconds.
    pub(crate) fn drop_plan(&self) {
        if let Some(next) = lock(&self.next_track).as_mut() {
            next.planned = Some(Decision::Unknown);
        }
    }

    /// Consumes the queued next track together with the join decision for its
    /// committed mode and queue contents, under the same lock.
    pub(crate) fn take_next_joined(
        &self,
        rate: u32,
        channels: u8,
        position: f64,
    ) -> Option<(QueuedTrack, Join)> {
        if !self.has_next.load(Ordering::Acquire) {
            return None;
        }
        let mut slot = lock(&self.next_track);
        let join = slot.as_mut()?.join(
            rate,
            channels,
            position,
            self.match_rates,
            !self.bit_perfect,
        );
        let taken = slot.take();
        self.has_next.store(false, Ordering::Release);
        taken.map(|queued| (queued.track, join))
    }

    /// Consumes the queued next track if it still joins with `plan`, setting up
    /// any required rate match before the tail is trimmed. On setup failure the
    /// plan is abandoned so Track A can finish untouched.
    pub(crate) fn take_planned(&self, plan: &MixPlan, rate: u32) -> Option<QueuedTrack> {
        if !self.has_next.load(Ordering::Acquire) {
            return None;
        }
        let mut slot = lock(&self.next_track);
        let next = slot.as_ref()?;
        if !matches!(&next.planned, Some(Decision::Mix(p)) if p == plan) {
            return None;
        }
        let format = next.track.decoder.format();
        if format.rate != rate {
            if !self.match_rates || self.bit_perfect {
                return None;
            }
            if let Err(e) = slot
                .as_mut()
                .expect("checked above")
                .track
                .decoder
                .matched_rate(rate)
            {
                log::warn!(
                    "lyra-audio: cannot match next track {} Hz to active output {rate} Hz for planned AutoMix: {e}",
                    format.rate
                );
                if let Some(next) = slot.as_mut() {
                    next.planned = Some(Decision::Unknown);
                    next.rate_match_failed = true;
                }
                return None;
            }
        }
        let taken = slot.take();
        self.has_next.store(false, Ordering::Release);
        taken.map(|next| next.track)
    }

    fn active_track_id(&self) -> Option<String> {
        let flipped = self.advance_boundaries(self.heard());
        let id = lock(&self.clock).track_id.clone();
        if flipped && !self.is_stopped() {
            (self.notify)();
        }
        id
    }

    fn active_duration(&self) -> Option<Duration> {
        let flipped = self.advance_boundaries(self.heard());
        let dur = lock(&self.clock).duration;
        if flipped && !self.is_stopped() {
            (self.notify)();
        }
        dur
    }

    /// Sample rate the active output segment is rendered at, following handoffs and transitions.
    fn render_sample_rate(&self) -> u32 {
        self.rate.load(Ordering::Acquire)
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    fn equalizer(&self) -> Option<Equalizer> {
        *lock(&self.equalizer)
    }

    /// Prepares the stored equalizer for the active stream rate off the realtime callback.
    pub(crate) fn prepared_equalizer(&self) -> Option<PreparedEqualizer> {
        let eq = self.equalizer();
        let rate = self.rate.load(Ordering::Acquire);
        eq.map(|eq| PreparedEqualizer::prepare(rate, Some(&eq)))
    }

    /// True when the active track or an already-queued rendition has a fixed level match.
    fn has_fixed_match(&self) -> bool {
        if lock(&self.loudness_match).is_some() {
            return true;
        }
        let clock = lock(&self.clock);
        clock
            .mix_change
            .is_some_and(|(_, _, _, _, loudness_match)| loudness_match.is_some())
            || clock.boundaries.iter().any(|b| b.loudness_match.is_some())
    }

    /// Whether the normalizer needs to run at all: Sound Check on, or a fixed match somewhere.
    fn loudness_processing(&self) -> bool {
        if self.bit_perfect {
            return false;
        }
        if lock(&self.loudness_norm).enabled {
            return true;
        }
        self.has_fixed_match()
    }

    /// Whether rendered gains are fixed, peak-bounded matches (kept strictly linear).
    pub(crate) fn loudness_linear(&self) -> bool {
        !self.bit_perfect && !self.loudness_norm_enabled() && self.has_fixed_match()
    }

    pub(crate) fn loudness_norm_enabled(&self) -> bool {
        lock(&self.loudness_norm).enabled
    }

    fn gain_with(
        settings: LoudnessSettings,
        bit_perfect: bool,
        loudness: Option<Loudness>,
        loudness_match: Option<LoudnessMatch>,
    ) -> f32 {
        if bit_perfect {
            return 0.0;
        }
        if settings.enabled {
            loudness.map_or(0.0, |l| l.gain_db(settings.target_lufs))
        } else {
            loudness_match.map_or(0.0, |m| m.gain_db)
        }
    }

    pub(crate) fn effective_loudness(&self) -> (bool, f32) {
        if self.bit_perfect {
            return (false, 0.0);
        }
        let settings = *lock(&self.loudness_norm);
        let enabled = self.loudness_processing();
        let gain_db = if settings.enabled {
            match *lock(&self.loudness) {
                Some(loudness) => loudness.gain_db(settings.target_lufs),
                None => *lock(&self.adaptive_gain_db),
            }
        } else {
            lock(&self.loudness_match).map_or(0.0, |m| m.gain_db)
        };
        (enabled, gain_db)
    }

    /// The gain for any rendition with the settings as they are now.
    pub(crate) fn gain_for(
        &self,
        loudness: Option<Loudness>,
        loudness_match: Option<LoudnessMatch>,
    ) -> f32 {
        let settings = *lock(&self.loudness_norm);
        Self::gain_with(settings, self.bit_perfect, loudness, loudness_match)
    }

    /// The gain for the frames that the RT thread renders now, and the one it has scheduled next:
    /// for a mix of known loudness, or for the next track. What is rendered can be a song ahead of
    /// what is heard.
    pub(crate) fn loudness_update_for_rt(&self) -> (bool, f32, Option<f32>, bool) {
        let settings = *lock(&self.loudness_norm);
        let bit_perfect = self.bit_perfect;
        let enabled = self.loudness_processing();
        let linear = enabled && !settings.enabled;
        let mut gain_db = if bit_perfect {
            0.0
        } else if settings.enabled {
            match *lock(&self.loudness) {
                Some(loudness) => loudness.gain_db(settings.target_lufs),
                None => *lock(&self.adaptive_gain_db),
            }
        } else {
            lock(&self.loudness_match).map_or(0.0, |m| m.gain_db)
        };
        let clock = lock(&self.clock);
        let submitted = self.in_flight.submitted.load(Ordering::Acquire);
        let mix = clock
            .mix_change
            .filter(|(_, loudness, ..)| loudness.is_some() || !settings.enabled)
            .map(|(at_frame, loudness, _, _, loudness_match)| (at_frame, loudness, loudness_match));
        let tracks = clock
            .boundaries
            .iter()
            .map(|b| (b.at_frame, b.loudness, b.loudness_match));
        for (at_frame, loudness, loudness_match) in mix.into_iter().chain(tracks) {
            let track_gain = Self::gain_with(settings, bit_perfect, loudness, loudness_match);
            if at_frame > submitted {
                return (enabled, gain_db, Some(track_gain), linear);
            }
            gain_db = track_gain;
        }
        (enabled, gain_db, None, linear)
    }

    pub(crate) fn sing_along(&self) -> SingAlongSettings {
        *lock(&self.sing_along)
    }

    pub(crate) fn set_loudness_norm(&self, enabled: bool, target_lufs: f32) {
        if self.bit_perfect {
            return;
        }
        let settings = LoudnessSettings {
            enabled,
            target_lufs,
        }
        .normalized();
        *lock(&self.loudness_norm) = settings;
        // Recompute adaptive gain immediately if no loudness is known and we already have a reading.
        if lock(&self.loudness).is_none()
            && let Some(m) = *lock(&self.measured)
        {
            *lock(&self.adaptive_gain_db) = Self::adaptive_gain(
                m.integrated_lufs,
                m.peak,
                m.measured_secs,
                settings.target_lufs,
            );
        }
        self.loudness_version.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub(crate) fn set_sing_along(&self, settings: SingAlongSettings) {
        if self.bit_perfect {
            return;
        }
        let settings = settings.normalized();
        *lock(&self.sing_along) = settings;
        if !settings.enabled {
            self.sing_along_bypassed.store(false, Ordering::Release);
        } else {
            let ch = usize::from(lock(&self.clock).format.channels);
            if !VocalReducer::supports_channels(ch) {
                self.sing_along_bypassed.store(true, Ordering::Release);
            }
        }
        self.sing_along_version.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub(crate) fn sing_along_bypassed(&self) -> bool {
        self.sing_along_bypassed.load(Ordering::Acquire)
    }

    fn adaptive_gain(lufs: f32, peak: f32, secs: f32, target_lufs: f32) -> f32 {
        let raw = loudness::compute_gain_db(lufs, Some(peak), target_lufs);
        if secs < 3.0 {
            // Conservative zero-boost during opening seconds so quiet intros never jump.
            raw.min(0.0)
        } else {
            // Gentle boost ceiling on first uncached play until full measurement is cached.
            raw.min(4.0)
        }
    }

    pub(crate) fn update_measurement(
        &self,
        track_gen: u64,
        integrated_lufs: f32,
        peak: f32,
        measured_secs: f32,
        meta: MeasurementMeta,
    ) {
        if !integrated_lufs.is_finite() || !peak.is_finite() {
            return;
        }
        let reading = LiveMeasurement {
            integrated_lufs,
            peak,
            measured_secs,
            mix: meta.mix,
            layout: meta.layout,
            has_sound_check: meta.has_sound_check,
            rate_matched: meta.rate_matched,
        };
        let audible_gen = self.transitions.load(Ordering::Acquire);
        if track_gen > audible_gen {
            // Track B decoded ahead inside the ring buffer: stage its measurement without
            // mutating the currently audible Track A's gain or active measurement!
            lock(&self.staged_measurements).insert(track_gen, reading);
            return;
        }
        if track_gen < audible_gen {
            return;
        }
        *lock(&self.measured) = Some(reading);
        // The other mix is measured before it is heard.
        let queued = lock(&self.clock).mix_change.is_some();
        if !self.bit_perfect && !queued && lock(&self.loudness).is_none() {
            let settings = *lock(&self.loudness_norm);
            let adaptive =
                Self::adaptive_gain(integrated_lufs, peak, measured_secs, settings.target_lufs);
            let mut slot = lock(&self.adaptive_gain_db);
            if (*slot - adaptive).abs() > 0.15 {
                *slot = adaptive;
                drop(slot);
                if settings.enabled {
                    self.loudness_version.fetch_add(1, Ordering::Release);
                    self.wake();
                }
            }
        }
    }

    pub(crate) fn record_completed_measurement(
        &self,
        track_id: Option<&str>,
        meter: &LoudnessMeter,
        meta: MeasurementMeta,
        start_offset: Duration,
        duration: Option<Duration>,
        complete: bool,
    ) {
        if meta.rate_matched {
            // A resampled rendition must never populate the track's native loudness cache.
            return;
        }
        let Some(id) = track_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let Some(integrated_lufs) = meter.integrated_lufs() else {
            return;
        };
        let measured_secs = meter.measured_secs();
        if measured_secs < 0.4 {
            return;
        }
        lock(&self.completed_measurements).push(CompletedMeasurement {
            complete,
            track_id: id.to_owned(),
            integrated_lufs,
            peak: meter.peak(),
            measured_secs,
            mix: meta.mix,
            layout: meta.layout,
            has_sound_check: meta.has_sound_check,
            start_offset,
            duration,
        });
    }

    /// The latest online measurement for the currently audible track, if any.
    pub(crate) fn measurement(&self) -> Option<LiveMeasurement> {
        *lock(&self.measured)
    }

    pub(crate) fn take_completed_measurements(&self) -> Vec<CompletedMeasurement> {
        std::mem::take(&mut *lock(&self.completed_measurements))
    }

    fn finish(&self, result: &Result<()>) {
        // The next song opens now, whatever is still on its way.
        self.advance_boundaries(self.in_flight.submitted.load(Ordering::Acquire));
        match result {
            Ok(()) => self.outcome.store(FINISHED, Ordering::Release),
            Err(e) => {
                *lock(&self.failure) = Some(e.to_string());
                self.outcome.store(FAILED, Ordering::Release);
            }
        }
    }
}

/// Lightweight cloneable handle for queuing upcoming tracks and observing seamless
/// transitions on a running [`Player`] from background monitor threads without holding
/// the player handle itself.
#[derive(Clone)]
pub struct QueueHandle {
    controls: Arc<Controls>,
}

impl QueueHandle {
    pub fn queue_next(&self, next: QueuedTrack) {
        self.controls.queue_next(next);
    }

    pub fn clear_next(&self) -> bool {
        self.controls.clear_next()
    }

    pub fn set_transition_mode(&self, mode: TransitionMode) {
        self.controls.set_transition_mode(mode);
    }

    pub fn active_track_id(&self) -> Option<String> {
        self.controls.active_track_id()
    }

    pub fn active_duration(&self) -> Option<Duration> {
        self.controls.active_duration()
    }

    pub fn transitions(&self) -> u64 {
        self.controls.transition_seq()
    }

    pub fn transition_seq(&self) -> u64 {
        self.controls.transition_seq()
    }

    pub fn sing_along_bypassed(&self) -> bool {
        self.controls.sing_along_bypassed()
    }

    pub fn position(&self) -> Duration {
        self.controls.played()
    }

    pub fn take_completed_measurements(&self) -> Vec<CompletedMeasurement> {
        self.controls.take_completed_measurements()
    }
}

/// Owns a single track. Dropping the handle cancels playback and joins both workers.
/// Every method may be called from any thread while the track plays.
pub struct Player {
    pub format: Format,
    controls: Arc<Controls>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Player {
    pub fn open(path: impl AsRef<Path>, output: Output) -> Result<Self> {
        Self::open_decoder(Decoder::open(path)?, output)
    }

    /// Plays an already opened decoder, such as [`Decoder::alac`] over a stream.
    pub fn open_decoder(decoder: Decoder, output: Output) -> Result<Self> {
        Self::open_decoder_with_pause(decoder, output, false)
    }

    /// Applies the initial pause before the audio worker can submit samples.
    pub fn open_decoder_with_pause(decoder: Decoder, output: Output, paused: bool) -> Result<Self> {
        Self::open_notifying(decoder, output, paused, || {})
    }

    /// Like [`Self::open_decoder_with_pause`], notifying the caller when the
    /// output worker pauses on device loss, transitions tracks, finishes naturally or fails.
    /// The callback runs off the realtime thread, after publishing the outcome. It must not join the player.
    pub fn open_notifying(
        decoder: Decoder,
        output: Output,
        paused: bool,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_track_notifying(None, None, decoder, output, paused, notify)
    }

    /// Like [`Self::open_notifying`], attaching initial `track_id` and `duration` metadata
    /// for seamless track-transition tracking.
    pub fn open_track_notifying(
        track_id: Option<String>,
        duration: Option<Duration>,
        mut decoder: Decoder,
        mut output: Output,
        paused: bool,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        if !output.bit_perfect && output.loudness_match.is_none() {
            output.loudness_match = decoder.loudness_match();
        }
        let output = output.without_processing();
        if output.bit_perfect {
            decoder.preserve_pcm();
        }
        let format = decoder.format();
        let track_id = track_id.filter(|id| !id.is_empty());
        let controls = Arc::new(Controls {
            notify: Box::new(notify),
            ..Controls::new(&output, format, track_id, duration)
        });
        controls.paused.store(paused, Ordering::Relaxed);
        controls.rate.store(format.rate, Ordering::Relaxed);
        let state = controls.clone();
        let worker = thread::Builder::new()
            .name("lyra-pipewire".into())
            .spawn(move || {
                let result = output::play(decoder, output, &state);
                state.finish(&result);
                if !state.is_stopped() {
                    (state.notify)();
                }
                result
            })?;
        Ok(Self {
            format,
            controls,
            worker: Some(worker),
        })
    }

    /// Queues a prepared next track to play after the current track via gapless,
    /// crossfade, or AutoMix transition. Replaces any unconsumed queued track.
    pub fn queue_next(&self, next: QueuedTrack) {
        self.controls.queue_next(next);
    }

    /// Removes a pending queued next track if the transition has not started yet.
    /// Returns true if a pending track was removed.
    pub fn clear_next(&self) -> bool {
        self.controls.clear_next()
    }

    /// Updates the transition mode on any pending queued next track.
    pub fn set_transition_mode(&self, mode: TransitionMode) {
        self.controls.set_transition_mode(mode);
    }

    /// Returns a cloneable [`QueueHandle`] for background monitor threads.
    pub fn queue_handle(&self) -> QueueHandle {
        QueueHandle {
            controls: self.controls.clone(),
        }
    }

    /// Track ID currently audible on this player (updates atomically across seamless transitions).
    pub fn active_track_id(&self) -> Option<String> {
        self.controls.active_track_id()
    }

    /// Known duration of the active track, if provided.
    pub fn active_duration(&self) -> Option<Duration> {
        self.controls.active_duration()
    }

    /// Sample rate the active output stream is rendered at. Unlike [`Player::format`], this
    /// follows rate changes from handoffs and transitions, including incoming tracks converted
    /// to the active output rate.
    pub fn render_sample_rate(&self) -> u32 {
        self.controls.render_sample_rate()
    }

    /// Number of audible seamless track transitions completed on this player.
    pub fn track_transitions(&self) -> u64 {
        self.controls.transition_seq()
    }

    /// Monotonic counter incremented whenever this player seamlessly advances across a track boundary.
    pub fn transition_seq(&self) -> u64 {
        self.controls.transition_seq()
    }

    /// The overlap between two songs being heard right now, `None` outside one. Follows the
    /// frames played, so it stands still while paused. Its `transition_seq` counts as
    /// [`Self::transition_seq`] does.
    pub fn blend(&self) -> Option<Blend> {
        self.controls.blend()
    }

    /// True when Sing-Along is enabled by the user, yet currently bypassed because the active
    /// stream is mono/near-mono or an unsupported channel layout.
    pub fn sing_along_bypassed(&self) -> bool {
        self.controls.sing_along_bypassed()
    }

    pub fn pause(&self) {
        self.controls.paused.store(true, Ordering::Release);
        self.controls.wake();
    }

    /// The description of the lost output until the user resumes playback.
    pub fn disconnected_output(&self) -> Option<String> {
        lock(&self.controls.disconnected).clone()
    }

    fn wake_worker(&self) {
        self.controls.wake();
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub fn resume(&self) {
        *lock(&self.controls.disconnected) = None;
        self.controls.paused.store(false, Ordering::Release);
        self.wake_worker();
    }

    pub fn is_paused(&self) -> bool {
        self.controls.is_paused()
    }

    pub fn stop(&self) {
        self.controls.stopped.store(true, Ordering::Release);
        self.wake_worker();
    }

    /// Whether a stop was requested, even if the workers are still exiting.
    pub fn is_stopped(&self) -> bool {
        self.controls.is_stopped()
    }

    /// Volume slider position, 0.0..=1.0, applied as the PipeWire stream's
    /// channel volumes through [`volume_gain`] within one loop cycle (≤ 20 ms).
    /// Out-of-range values are clamped; NaN and infinities are ignored.
    pub fn set_volume(&self, volume: f32) {
        if self.controls.bit_perfect {
            return;
        }
        if let Some(volume) = volume::slider(volume) {
            self.controls
                .volume
                .store(volume.to_bits(), Ordering::Relaxed);
            self.controls.wake();
        }
    }

    pub fn volume(&self) -> f32 {
        self.controls.volume()
    }

    /// Glides to the new settings from the next PipeWire buffer. None (or a flat equalizer)
    /// ends in an exact bypass. Boosts that would clip are limited instead.
    pub fn set_equalizer(&self, eq: Option<Equalizer>) {
        if self.controls.bit_perfect {
            return;
        }
        *lock(&self.controls.equalizer) = eq;
        self.controls
            .equalizer_version
            .fetch_add(1, Ordering::Release);
        self.controls.wake();
    }

    /// Enables or disables loudness normalisation and updates the target loudness in LUFS.
    pub fn set_loudness_norm(&self, enabled: bool, target_lufs: f32) {
        self.controls.set_loudness_norm(enabled, target_lufs);
    }

    /// Enables, disables, or updates the vocal level for real-time Sing-Along vocal reduction.
    pub fn set_sing_along(&self, settings: SingAlongSettings) {
        self.controls.set_sing_along(settings);
    }

    /// The online EBU R128 measurement of the active track, once at least one gated 400 ms block
    /// has been measured.
    pub fn measurement(&self) -> Option<LiveMeasurement> {
        self.controls.measurement()
    }

    /// Drains any finalized measurements from tracks that finished via seamless transitions.
    pub fn take_completed_measurements(&self) -> Vec<CompletedMeasurement> {
        self.controls.take_completed_measurements()
    }

    /// Source frames handed to PipeWire since open. Updated once per graph
    /// cycle; it leads what is audible by the device latency (a quantum or two).
    /// Frozen while paused. Equals the track's frames once finished.
    pub fn position_frames(&self) -> u64 {
        self.controls.in_flight.submitted.load(Ordering::Relaxed)
    }

    /// Same as [`Player::position_frames`].
    pub fn submitted_frames(&self) -> u64 {
        self.position_frames()
    }

    /// Audio heard since open, across the rates a [`Handoff`] may switch between. Unlike
    /// [`Player::position_frames`], it leaves out what the device still has to play.
    pub fn position(&self) -> std::time::Duration {
        self.controls.played()
    }

    pub fn state(&self) -> PlayerState {
        // Checked before the outcome: a worker records it before exiting.
        let exited = self.worker.as_ref().is_none_or(|w| w.is_finished());
        match self.controls.outcome.load(Ordering::Acquire) {
            FINISHED => PlayerState::Finished,
            FAILED => PlayerState::Failed(lock(&self.controls.failure).clone().unwrap_or_default()),
            // A panicking worker never records an outcome.
            _ if exited => PlayerState::Failed(Error::Worker.to_string()),
            _ if self.is_paused() => PlayerState::Paused,
            _ if !self.position().is_zero() || self.track_transitions() > 0 => PlayerState::Playing,
            _ => PlayerState::Starting,
        }
    }

    /// Consume the controls. On output loss there is no one left to resume,
    /// so return the number of frames submitted before the pause.
    pub fn wait(mut self) -> Result<u64> {
        self.controls.waiting.store(true, Ordering::Release);
        self.wake_worker();
        self.join()?;
        Ok(self.submitted_frames())
    }

    fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| Error::Worker)??;
        }
        Ok(())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
        let _ = self.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_sample_rate_follows_output_segments_and_rate_matched_transitions() {
        let format = Format {
            codec: "alac",
            rate: 44_100,
            channels: 2,
        };
        let controls = Arc::new(Controls::new(&Output::default(), format, None, None));
        let player = Player {
            format,
            controls: Arc::clone(&controls),
            worker: None,
        };
        assert_eq!(player.render_sample_rate(), 44_100);

        // A rate-matched incoming track stays inside the active output segment at its rate,
        // even though its source format reports another rate.
        controls.push_boundary(TrackBoundary {
            at_frame: 0,
            b_offset: Duration::ZERO,
            track_id: "incoming".into(),
            format,
            duration: None,
            loudness: None,
            loudness_match: None,
        });
        assert!(controls.advance_boundaries(0));
        assert_eq!(player.render_sample_rate(), 44_100);

        // A quality handoff that reopens the output changes the rendered rate.
        controls.next_segment(96_000, 2);
        assert_eq!(player.render_sample_rate(), 96_000);

        // A gapless track transition at another rate reopens at that track's rate.
        controls.flip_to_next_segment(
            "next".into(),
            Format {
                codec: "aac",
                rate: 48_000,
                channels: 2,
            },
            None,
            Duration::ZERO,
            None,
            None,
        );
        assert_eq!(player.render_sample_rate(), 48_000);
    }
}
