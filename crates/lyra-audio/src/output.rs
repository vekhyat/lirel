// Windows uses the parts of this file that PipeWire has no say in.
#![cfg_attr(windows, allow(dead_code, unused_imports))]

use crate::{
    Controls, Decoder, EqFilter, Error, GainNormalizer, InFlight, Join, LoudnessMeter,
    MeasurementMeta, Output, Overlap, PreparedEqualizer, QueuedTrack, Result, SingAlongSettings,
    TrackBoundary, VocalReducer,
    automix::{self, plan::MixPlan},
    lock, mixer,
};
#[cfg(unix)]
use crate::{devices, rates, volume};
#[cfg(unix)]
use pipewire as pw;
#[cfg(unix)]
use pw::{
    loop_::Timeout,
    node::Node,
    properties::{PropertiesBox, properties},
    registry::GlobalObject,
    spa,
    stream::{StreamBox, StreamFlags, StreamState},
    types::ObjectType,
};
use rtrb::{Consumer, Producer, RingBuffer};
#[cfg(unix)]
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{Pod, Value, serialize::PodSerializer},
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    io::Cursor,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
#[path = "output/windows.rs"]
#[allow(unsafe_code)]
mod wasapi;
#[cfg(windows)]
pub(crate) use wasapi::Waker;
#[cfg(windows)]
use wasapi::render_stream;

const TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const NODE_NAME: &str = "lyra.audio";
#[cfg(unix)]
const HOLD_TIMEOUT: Duration = Duration::from_millis(250);
/// Ring buffer capacity in seconds: absorbs FairPlay key opens, fMP4 fragment
/// decryption bursts, and transient CDN jitter while keeping startup instant.
const BUFFER_SECONDS: usize = 4;
const MAX_CHANNELS: usize = 8;

const ERR_NONE: u8 = 0;
#[cfg(unix)]
const ERR_FORMAT: u8 = 1;
#[cfg(unix)]
const ERR_CLOCK: u8 = 2;
#[cfg(unix)]
const ERR_PLANE: u8 = 3;
#[cfg(unix)]
const ERR_UNMAPPED: u8 = 4;

struct ResetOnDrop<'a, T>(&'a std::sync::Mutex<Option<T>>);

impl<T> Drop for ResetOnDrop<'_, T> {
    fn drop(&mut self) {
        *lock(self.0) = None;
    }
}

#[cfg(unix)]
fn write_chunk(data: &mut spa::buffer::Data, stride: usize, chunk_size: u32) {
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = chunk_size;
}

/// Shared progress flags between the decode producer and PipeWire output thread.
struct FeedSync {
    done: AtomicBool,
    has_audio: AtomicBool,
    prefill_ready: AtomicBool,
    pw_thread: thread::Thread,
}

impl FeedSync {
    fn new(has_carry: bool) -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            has_audio: AtomicBool::new(has_carry),
            prefill_ready: AtomicBool::new(false),
            pw_thread: thread::current(),
        })
    }

    fn signal_ready(&self, controls: &Controls) {
        self.prefill_ready.store(true, Ordering::Release);
        controls.wake();
        self.pw_thread.unpark();
    }
}

/// Target ~21 ms per PipeWire quantum at every sample rate so 96/192 kHz streams
/// do not default to 2–5 ms quantums and stutter under UI or OS load.
fn latency_frames(rate: u32) -> u32 {
    match rate {
        96_001.. => 4096,
        48_001.. => 2048,
        _ => 1024,
    }
}

/// Frame-accurate RT Sound Check gain update scheduled by the decode thread at exact
/// crossfade overlap start/end frames and wherever another song takes over.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScheduledGain {
    at_frame: u64,
    /// What the samples from here on lack because the blend matched the levels of its two songs.
    mix_db: f32,
    /// The gain of the song that takes over here.
    song_db: Option<f32>,
}

/// Loudness settings for the RT thread: whether to process, the gain of the song being heard,
/// that of the one behind it once its samples are queued, and whether gains are fixed matches.
type LoudnessUpdate = (bool, f32, Option<f32>, bool);

/// Fixed-capacity stack queue for pending [`ScheduledGain`] events on the RT audio thread
/// (zero heap allocations on PipeWire's real-time data loop).
#[derive(Default)]
struct PendingGains {
    buf: [Option<ScheduledGain>; 16],
    len: usize,
}

impl PendingGains {
    fn drain_from(&mut self, rx: &mut Consumer<ScheduledGain>) {
        while self.len < self.buf.len() {
            let Ok(ev) = rx.pop() else {
                break;
            };
            self.push(ev);
        }
    }

    fn push(&mut self, ev: ScheduledGain) {
        if self.len >= self.buf.len() {
            return;
        }
        // Keep sorted by `at_frame` (usually already monotonic; insertion sort on <=16 items).
        let mut idx = self.len;
        while idx > 0 {
            if let Some(prev) = self.buf[idx - 1]
                && prev.at_frame > ev.at_frame
            {
                self.buf[idx] = Some(prev);
                idx -= 1;
            } else {
                break;
            }
        }
        self.buf[idx] = Some(ev);
        self.len += 1;
    }

    /// The settings changed after the next song's gain was scheduled.
    fn set_next_song(&mut self, gain_db: f32) {
        let mut queued = self.buf.iter_mut().flatten();
        if let Some(song_db) = queued.find_map(|ev| ev.song_db.as_mut()) {
            *song_db = gain_db;
        }
    }

    #[inline]
    fn peek(&self) -> Option<ScheduledGain> {
        if self.len == 0 { None } else { self.buf[0] }
    }

    fn pop(&mut self) -> Option<ScheduledGain> {
        if self.len == 0 {
            return None;
        }
        let first = self.buf[0].take();
        for i in 1..self.len {
            self.buf[i - 1] = self.buf[i].take();
        }
        self.len -= 1;
        first
    }
}

/// Takes up new Sound Check settings and scheduled gains, ahead of each RT buffer.
fn update_gains(
    norm_rx: &mut Consumer<LoudnessUpdate>,
    gain_rx: &mut Consumer<ScheduledGain>,
    pending: &mut PendingGains,
    normalizer: &mut GainNormalizer,
) {
    let mut latest = None;
    while let Ok(update) = norm_rx.pop() {
        latest = Some(update);
    }
    pending.drain_from(gain_rx);
    if let Some((enabled, song_db, next_db, linear)) = latest {
        normalizer.set_linear(linear);
        normalizer.set(enabled, song_db);
        if let Some(next_db) = next_db {
            pending.set_next_song(next_db);
        }
    }
}

/// Rescales a decoded frame count across a mid-track sample-rate switch so `position`
/// (`start + track_frames / rate`) stays continuous when reopening the output.
pub(crate) fn rescale_frames(frames: u64, from_rate: u32, to_rate: u32) -> u64 {
    if from_rate == 0 || from_rate == to_rate {
        return frames;
    }
    let scaled = (u128::from(frames) * u128::from(to_rate) + u128::from(from_rate) / 2)
        / u128::from(from_rate);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// The device that `output` plays bit-perfect sound to. A new session starts on the system default
/// while the chosen device is unplugged, like other playback.
#[cfg(windows)]
fn session_device(output: &Output) -> Result<String> {
    let chosen = output.target.clone();
    output.session.device(|| {
        chosen
            .filter(|id| crate::devices::is_active(id))
            .map_or_else(crate::devices::default_id, Ok)
    })
}

#[cfg(not(windows))]
fn session_device(_: &Output) -> Result<String> {
    Err(Error::Output("bit-perfect audio needs Windows".into()))
}

/// Plays `decoder`, and the songs queued after it, to the end.
pub(super) fn play(mut decoder: Decoder, mut output: Output, controls: &Controls) -> Result<()> {
    if output.bit_perfect {
        let device = session_device(&output).map_err(|err| output.session.refuse(err))?;
        output.target = Some(device);
    }
    // Samples of a new rate or channel layout that arrived with the switch to it (see `Fed::Format`).
    let mut carry = Vec::new();
    let mut first = true;
    let mut track_frames_so_far = 0u64;
    let mut feed_track_id = controls.active_track_id();
    let mut decode_track_gen = 0u64;
    let mut current_start_offset = output.start_offset;
    let mut current_duration = controls.active_duration();
    let mut meter = None;
    let mut target = output.clone();
    loop {
        let format = decoder.format();
        let (fed, result) = play_at_format(
            decoder,
            carry,
            first,
            track_frames_so_far,
            feed_track_id.clone(),
            decode_track_gen,
            current_start_offset,
            current_duration,
            meter.take(),
            target,
            controls,
            format.rate,
            format.channels,
        );
        // Of two failures the output's counts: after any other the app opens the song again.
        let fed = match fed {
            Err(_) if output.bit_perfect && result.is_err() => return result,
            fed => fed?,
        };
        if matches!(fed, Fed::End) {
            return result;
        }
        target = still_connected(output.clone());
        match fed {
            Fed::End => return result,
            // A handoff brought another rate or channel count:
            // drain this stream, then open one at the new format.
            Fed::Format {
                decoder: next,
                carry: samples,
                track_frames,
                track_id,
                track_gen,
                start_offset,
                duration,
                meter: measured,
                metadata_changed,
            } => {
                result?;
                if controls.is_stopped() {
                    return Ok(());
                }
                let next_format = next.format();
                let next_layout = next.layout();
                log::info!(
                    "lyra-audio: reopening the output at {} Hz {} ch (was {} Hz {} ch)",
                    next_format.rate,
                    next_format.channels,
                    format.rate,
                    format.channels
                );
                controls.next_segment(next_format.rate, next_format.channels);
                if measured.is_none() || metadata_changed {
                    controls.change_mix(
                        next.loudness,
                        next_format.mix(),
                        next_layout,
                        next.loudness_match(),
                    );
                }
                decoder = next;
                carry = samples;
                track_frames_so_far = rescale_frames(track_frames, format.rate, next_format.rate);
                feed_track_id = track_id;
                decode_track_gen = track_gen;
                current_start_offset = start_offset;
                current_duration = duration;
                meter = measured;
                first = false;
            }
            // Track A drained cleanly and Track B begins at a different sample rate or channel layout.
            Fed::NextTrackFormat {
                next,
                carry: samples,
                b_offset,
                track_gen,
            } => {
                result?;
                if controls.is_stopped() {
                    return Ok(());
                }
                let next_format = next.decoder.format();
                log::info!(
                    "lyra-audio: seamless track transition reopening output at {} Hz {} ch (was {} Hz {} ch)",
                    next_format.rate,
                    next_format.channels,
                    format.rate,
                    format.channels
                );
                let next_id = next.track_id.clone();
                let next_duration = next.duration;
                controls.flip_to_next_segment(
                    next.track_id,
                    next_format,
                    next_duration,
                    b_offset,
                    next.loudness,
                    next.decoder.loudness_match(),
                );
                decoder = next.decoder;
                carry = samples;
                track_frames_so_far =
                    (b_offset.as_secs_f64() * f64::from(next_format.rate)).round() as u64;
                feed_track_id = (!next_id.is_empty()).then_some(next_id);
                decode_track_gen = track_gen;
                current_start_offset = Duration::ZERO;
                current_duration = next_duration;
                first = false;
            }
        }
    }
}

/// How a feed ended.
enum Fed {
    /// The track ended, or playback stopped.
    End,
    /// The active track moved to another rate or channel count (quality handoff).
    Format {
        decoder: Decoder,
        carry: Vec<i32>,
        track_frames: u64,
        track_id: Option<String>,
        track_gen: u64,
        start_offset: Duration,
        duration: Option<Duration>,
        /// What was measured so far, for more of the same mix.
        meter: Option<Box<LoudnessMeter>>,
        /// The replacement source's loudness or match metadata differs from the old source's.
        metadata_changed: bool,
    },
    /// Track A ended without overlap and Track B requires a different sample rate or channel layout.
    NextTrackFormat {
        next: QueuedTrack,
        carry: Vec<i32>,
        b_offset: Duration,
        track_gen: u64,
    },
}

#[cfg(unix)]
fn error_message(code: u8) -> Option<&'static str> {
    match code {
        ERR_FORMAT => Some("unexpected negotiated PCM format"),
        ERR_CLOCK => Some("graph rate differs from the source rate"),
        ERR_PLANE => Some("missing output plane"),
        ERR_UNMAPPED => Some("unmapped output buffer"),
        _ => None,
    }
}

/// Plays `decoder` at `(rate, channels)` until the track ends or a handoff/transition changes format.
#[allow(clippy::too_many_arguments)]
fn play_at_format(
    decoder: Decoder,
    carry: Vec<i32>,
    first: bool,
    track_frames_so_far: u64,
    feed_track_id: Option<String>,
    decode_track_gen: u64,
    current_start_offset: Duration,
    current_duration: Option<Duration>,
    meter: Option<Box<LoudnessMeter>>,
    output: Output,
    controls: &Controls,
    rate: u32,
    channels: u8,
) -> (Result<Fed>, Result<()>) {
    let precision = decoder.pcm_precision();
    let ch = usize::from(channels).max(1);
    // Four seconds of interleaved frames, independent of track duration. Capacity is an
    // exact multiple of `ch`, and both sides transfer whole frames, preserving alignment.
    let (writer, reader) = RingBuffer::<i32>::new(rate as usize * BUFFER_SECONDS * ch);
    let (gain_sched_tx, gain_sched_rx) = RingBuffer::<ScheduledGain>::new(32);
    let sync = FeedSync::new(!carry.is_empty());
    thread::scope(|scope| {
        let feed_sync = sync.clone();
        let worker = match thread::Builder::new()
            .name("lyra-decode".into())
            // Streamed packets decrypt on this thread inside FairPlay's native code.
            .stack_size(lyra_fairplay::FFI_STACK_SIZE)
            .spawn_scoped(scope, move || {
                *lock(&controls.decode_thread) = Some(thread::current());
                let _guard = ResetOnDrop(&controls.decode_thread);
                let result = feed(
                    decoder,
                    writer,
                    gain_sched_tx,
                    controls,
                    carry,
                    first,
                    track_frames_so_far,
                    feed_track_id,
                    decode_track_gen,
                    current_start_offset,
                    current_duration,
                    meter,
                    rate,
                    channels,
                    &feed_sync,
                );
                feed_sync.done.store(true, Ordering::Release);
                feed_sync.signal_ready(controls);
                result
            }) {
            Ok(worker) => worker,
            Err(e) => return (Err(e.into()), Ok(())),
        };
        let result = if controls.is_stopped() {
            drop(reader);
            drop(gain_sched_rx);
            Ok(())
        } else {
            let session = output.bit_perfect.then(|| output.session.clone());
            render(
                rate,
                channels,
                precision,
                output,
                reader,
                gain_sched_rx,
                sync,
                controls,
            )
            // Before waiting for the decoder below, which may be downloading: until then another
            // player could start.
            .map_err(|err| match &session {
                Some(session) => session.refuse(err),
                None => err,
            })
        };
        // The consumer is gone. Wake a full-ring producer immediately on skip.
        worker.thread().unpark();
        let fed = worker.join().map_err(|_| Error::Worker).and_then(|r| r);
        (fed, result)
    })
}

/// Two PipeWire quantums (~42 ms), capped at 125 ms: fast startup without underruns.
fn prefill_frames(rate: u32) -> usize {
    (latency_frames(rate) as usize * 2)
        .min(rate as usize / 8)
        .max(1)
}

fn push_counted(
    writer: &mut Producer<i32>,
    samples: &[i32],
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
    produced_frames: &mut u64,
) -> bool {
    let whole = samples.len() - samples.len() % channels;
    if whole == 0 {
        return true;
    }
    if !push(writer, &samples[..whole], channels, controls, prefill) {
        return false;
    }
    *produced_frames += (whole / channels) as u64;
    true
}

fn flush_deque(
    buf: &mut VecDeque<i32>,
    writer: &mut Producer<i32>,
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
    produced_frames: &mut u64,
) -> bool {
    if buf.is_empty() {
        return true;
    }
    let slice = buf.make_contiguous();
    let ok = push_counted(writer, slice, channels, controls, prefill, produced_frames);
    buf.clear();
    ok
}

fn flush_prefix(
    buf: &mut VecDeque<i32>,
    samples: usize,
    writer: &mut Producer<i32>,
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
    produced_frames: &mut u64,
) -> bool {
    let count = samples.min(buf.len());
    let count = count - count % channels;
    if count == 0 {
        return true;
    }
    let slice = buf.make_contiguous();
    if !push_counted(
        writer,
        &slice[..count],
        channels,
        controls,
        prefill,
        produced_frames,
    ) {
        return false;
    }
    buf.drain(..count);
    true
}

#[allow(clippy::too_many_arguments)]
fn feed(
    mut decoder: Decoder,
    mut writer: Producer<i32>,
    mut gain_sched_tx: Producer<ScheduledGain>,
    controls: &Controls,
    carry: Vec<i32>,
    first: bool,
    mut track_frames_so_far: u64,
    mut current_track_id: Option<String>,
    mut decode_track_gen: u64,
    mut current_start_offset: Duration,
    mut current_duration: Option<Duration>,
    meter: Option<Box<LoudnessMeter>>,
    rate: u32,
    channels: u8,
    sync: &FeedSync,
) -> Result<Fed> {
    let precision = decoder.pcm_precision();
    let ch = usize::from(channels).max(1);
    let ring_cap_samples = rate as usize * BUFFER_SECONDS * ch;
    let min_ring_samples = rate as usize * ch;
    let mut any = !first;
    let mut segment_produced = 0u64;
    let mut meter = meter.map_or_else(
        || LoudnessMeter::new(rate, channels),
        |meter| meter.at_rate(rate),
    );
    // The opening source carries known metadata only on the output controls. Keep the
    // decoder's per-block metadata aligned with it so a later handoff that removes or
    // changes that metadata is visible as a change.
    if decoder.loudness.is_none() {
        decoder.loudness = *lock(&controls.loudness);
    }
    if decoder.loudness_match().is_none() && !controls.bit_perfect {
        decoder.set_loudness_match(*lock(&controls.loudness_match));
    }
    let mut mix = decoder.format().mix();
    let mut layout = decoder.layout();
    let mut has_sound_check = decoder.has_sound_check();
    let mut rate_matched = decoder.rate_matched();
    let mut loudness = decoder.loudness;
    let mut loudness_match = decoder.loudness_match();
    let meter_publish_step = (u64::from(rate) * 4 / 10).max(1);
    let mut next_meter_publish = meter.measured_frames() + meter_publish_step;
    let mut prefill = Prefill {
        left: prefill_frames(rate)
            + VocalReducer::lookahead_frames(rate, ch, controls.sing_along()),
        sent_any: !carry.is_empty(),
        sync,
    };
    if !carry.is_empty() {
        meter.add_frames(&carry);
    }
    if !push_counted(
        &mut writer,
        &carry,
        ch,
        controls,
        &mut prefill,
        &mut segment_produced,
    ) {
        return Ok(Fed::End);
    }
    track_frames_so_far += (carry.len() / ch) as u64;

    let mut tail_a: VecDeque<i32> = VecDeque::new();
    // Set once the next song could not be decoded: this one plays to its own end, and the player
    // opens the next one anew.
    let mut last = false;

    loop {
        // Set where the song is left early for a planned blend, with what the block holds past it.
        let mut planned: Option<(QueuedTrack, MixPlan, Vec<i32>)> = None;
        while let Some(block) = decoder.next_pcm()? {
            any = true;
            if block.rate != rate
                || block.channels != channels
                || (controls.bit_perfect && block.precision != precision)
            {
                if let Some(lufs) = meter.integrated_lufs() {
                    controls.update_measurement(
                        decode_track_gen,
                        lufs,
                        meter.peak(),
                        meter.measured_secs(),
                        MeasurementMeta {
                            mix,
                            layout,
                            has_sound_check,
                            rate_matched,
                        },
                    );
                }
                if !flush_deque(
                    &mut tail_a,
                    &mut writer,
                    ch,
                    controls,
                    &mut prefill,
                    &mut segment_produced,
                ) {
                    return Ok(Fed::End);
                }
                let samples = block.samples.to_vec();
                let metadata_changed =
                    block.loudness != loudness || block.loudness_match != loudness_match;
                let meter = (block.mix == mix
                    && block.layout == layout
                    && block.rate_matched == rate_matched)
                    .then(|| Box::new(meter));
                return Ok(Fed::Format {
                    decoder,
                    carry: samples,
                    track_frames: track_frames_so_far,
                    track_id: current_track_id,
                    track_gen: decode_track_gen,
                    start_offset: current_start_offset,
                    duration: current_duration,
                    meter,
                    metadata_changed,
                });
            }

            let mix_changed = block.mix != mix || block.layout != layout;
            let metadata_changed =
                block.loudness != loudness || block.loudness_match != loudness_match;
            if mix_changed || metadata_changed {
                if mix_changed {
                    // The network changed the rendition, and the other mix or rendering has
                    // another level.
                    mix = block.mix;
                    layout = block.layout;
                    meter = LoudnessMeter::new(rate, channels);
                    rate_matched = block.rate_matched;
                    next_meter_publish = meter_publish_step;
                } else {
                    // The same mix and layout keep measuring the same rendition; a quality
                    // handoff's metadata still takes effect where its samples begin.
                    rate_matched |= block.rate_matched;
                }
                let at_frame = segment_produced + (tail_a.len() / ch) as u64;
                // Without a known level the meter takes over once the rendition is heard.
                if !controls.bit_perfect
                    && (block.loudness.is_some() || !controls.loudness_norm_enabled())
                {
                    let _ = gain_sched_tx.push(ScheduledGain {
                        at_frame,
                        mix_db: 0.0,
                        song_db: Some(controls.gain_for(block.loudness, block.loudness_match)),
                    });
                }
                controls.push_mix_change(
                    at_frame,
                    block.loudness,
                    mix,
                    layout,
                    block.loudness_match,
                );
                loudness = block.loudness;
                loudness_match = block.loudness_match;
            } else {
                rate_matched |= block.rate_matched;
            }
            has_sound_check = block.has_sound_check;
            meter.add_frames(block.samples);
            if meter.measured_frames() >= next_meter_publish {
                next_meter_publish = meter.measured_frames() + meter_publish_step;
                if let Some(lufs) = meter.integrated_lufs() {
                    controls.update_measurement(
                        decode_track_gen,
                        lufs,
                        meter.peak(),
                        meter.measured_secs(),
                        MeasurementMeta {
                            mix,
                            layout,
                            has_sound_check,
                            rate_matched,
                        },
                    );
                }
            }

            let block_frames = (block.samples.len() / ch) as u64;
            track_frames_so_far += block_frames;

            let start = current_start_offset.as_secs_f64();
            let position = start + track_frames_so_far as f64 / f64::from(rate);
            let join = (!last)
                .then(|| controls.peek_join(rate, channels, position))
                .flatten()
                .unwrap_or(Join::Gapless);
            let lookahead_frames = match &join {
                Join::Gapless => 0,
                Join::Tail(frames) => *frames,
                Join::Planned(plan) => mixer::planned_tail_frames(plan, rate),
            };
            if let Join::Planned(plan) = &join {
                let stop = ((plan.last().from - start) * f64::from(rate)).round() as i64;
                let past = track_frames_so_far as i64 - stop;
                if past >= 0 {
                    let keep = block.samples.len() - (past as usize * ch).min(block.samples.len());
                    let whole =
                        past as u64 <= block_frames && tail_a.len() + keep >= lookahead_frames * ch;
                    if whole && let Some(next) = controls.take_planned(plan, rate) {
                        tail_a.extend(&block.samples[..keep]);
                        track_frames_so_far -= past as u64;
                        planned = Some((next, plan.clone(), block.samples[keep..].to_vec()));
                        break;
                    }
                    controls.drop_plan();
                }
            }
            if lookahead_frames == 0 {
                // Fast path (Gapless or no queued track): zero lookahead delay, push straight to ring.
                if !tail_a.is_empty()
                    && !flush_deque(
                        &mut tail_a,
                        &mut writer,
                        ch,
                        controls,
                        &mut prefill,
                        &mut segment_produced,
                    )
                {
                    return Ok(Fed::End);
                }
                if !push_counted(
                    &mut writer,
                    block.samples,
                    ch,
                    controls,
                    &mut prefill,
                    &mut segment_produced,
                ) {
                    return Ok(Fed::End);
                }
            } else {
                let max_tail_samples = lookahead_frames * ch;
                tail_a.extend(block.samples.iter().copied());
                if tail_a.len() > max_tail_samples {
                    let excess = tail_a.len() - max_tail_samples;
                    if !flush_prefix(
                        &mut tail_a,
                        excess,
                        &mut writer,
                        ch,
                        controls,
                        &mut prefill,
                        &mut segment_produced,
                    ) {
                        return Ok(Fed::End);
                    }
                }
                // Never starve PipeWire's ring buffer while accumulating a lookahead tail.
                let queued_in_ring = ring_cap_samples.saturating_sub(writer.slots());
                if queued_in_ring < min_ring_samples && tail_a.len() >= ch {
                    let need = (min_ring_samples - queued_in_ring).min(tail_a.len());
                    if !flush_prefix(
                        &mut tail_a,
                        need,
                        &mut writer,
                        ch,
                        controls,
                        &mut prefill,
                        &mut segment_produced,
                    ) {
                        return Ok(Fed::End);
                    }
                }
            }
        }

        // Track A reached EOF. Finalize its online EBU R128 measurement before checking Track B.
        if let Some(lufs) = meter.integrated_lufs() {
            controls.update_measurement(
                decode_track_gen,
                lufs,
                meter.peak(),
                meter.measured_secs(),
                MeasurementMeta {
                    mix,
                    layout,
                    has_sound_check,
                    rate_matched,
                },
            );
        }
        // A song left early is only over once the blend with the next one is ready.
        // AutoMix can leave early, a layout change resets only the meter, and a rate-matched
        // rendition cannot certify the native track. None of those establish a peak bound
        // for the entire native rendition.
        let complete = planned.is_none()
            && !rate_matched
            && current_start_offset.is_zero()
            && meter.measured_frames() == track_frames_so_far;
        let record = |meter: &LoudnessMeter| {
            controls.record_completed_measurement(
                current_track_id.as_deref(),
                meter,
                MeasurementMeta {
                    mix,
                    layout,
                    has_sound_check,
                    rate_matched,
                },
                current_start_offset,
                current_duration,
                complete,
            );
        };
        if planned.is_none() {
            record(&meter);
        }

        // Check for a prepared next track. The join decision is committed under
        // the same lock as taking the track, so matching never uses a stale
        // mode from an earlier peek.
        let position =
            current_start_offset.as_secs_f64() + track_frames_so_far as f64 / f64::from(rate);
        let (next, plan, rest, committed_join) = match planned {
            Some((next, plan, rest)) => (Some(next), Some(plan), rest, Join::Gapless),
            None if last => (None, None, Vec::new(), Join::Gapless),
            None => match controls.take_next_joined(rate, channels, position) {
                Some((next, join)) => (Some(next), None, Vec::new(), join),
                None => (None, None, Vec::new(), Join::Gapless),
            },
        };
        let Some(mut next) = next else {
            if !flush_deque(
                &mut tail_a,
                &mut writer,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            ) {
                return Ok(Fed::End);
            }
            break;
        };

        if controls.is_stopped() {
            return Ok(Fed::End);
        }

        let mut next_fmt = next.decoder.format();
        let next_layout = next.decoder.layout();
        let next_match = next.decoder.loudness_match();
        let next_sound_check = next.decoder.has_sound_check();
        let next_gen = decode_track_gen + 1;
        let need_overlap = plan.is_some() || committed_join != Join::Gapless;

        // Match an incoming track at another sample rate to the active output
        // for a processed transition. Same-rate tracks are untouched, channel
        // layouts are never remapped, gapless/bit-perfect outputs stay on the
        // boundary-switch path, and exclusive output suppresses only the
        // mixed-rate conversion.
        if need_overlap
            && controls.can_match_rate()
            && next_fmt.channels == channels
            && next_fmt.rate != rate
        {
            match next.decoder.matched_rate(rate) {
                Ok(()) => next_fmt = next.decoder.format(),
                Err(e) => log::warn!(
                    "lyra-audio: cannot match next track {} Hz to active output {rate} Hz: {e}",
                    next_fmt.rate
                ),
            }
        }
        let next_rate_matched = next.decoder.rate_matched();

        let same_format = next_fmt.rate == rate
            && next_fmt.channels == channels
            && (!controls.bit_perfect || next.decoder.pcm_precision() == precision);
        if !need_overlap || !same_format {
            // Ended early for a song at another rate: it goes out fading, and the next one
            // comes in at its first sound.
            let mut carry = Vec::new();
            let mut b_offset = Duration::ZERO;
            if let Some(plan) = &plan {
                match mixer::skip_silence(&mut next.decoder) {
                    Ok((c, off)) => {
                        carry = c;
                        b_offset = off;
                    }
                    Err(e) => {
                        log::warn!(
                            "lyra-audio: next track intro decode failed, finishing current track: {e}"
                        );
                        track_frames_so_far += (rest.len() / ch) as u64;
                        tail_a.extend(rest);
                        last = true;
                        continue;
                    }
                }
                record(&meter);
                let tail = tail_a.make_contiguous();
                let from = tail.len() - mixer::planned_tail_frames(plan, rate) * ch;
                automix::render::fade_away(&mut tail[from..], ch);
            }
            if !flush_deque(
                &mut tail_a,
                &mut writer,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            ) {
                return Ok(Fed::End);
            }
            if same_format {
                let next_id = next.track_id.clone();
                let next_duration = next.duration;
                let _ = gain_sched_tx.push(ScheduledGain {
                    at_frame: segment_produced,
                    mix_db: 0.0,
                    song_db: Some(controls.gain_for(next.loudness, next_match)),
                });
                controls.push_boundary(TrackBoundary {
                    at_frame: segment_produced,
                    b_offset: Duration::ZERO,
                    track_id: next.track_id,
                    format: next_fmt,
                    duration: next_duration,
                    loudness: next.loudness,
                    loudness_match: next_match,
                });
                decoder = next.decoder;
                decoder.loudness = next.loudness;
                decoder.set_loudness_match(next_match);
                track_frames_so_far = 0;
                current_track_id = (!next_id.is_empty()).then_some(next_id);
                decode_track_gen = next_gen;
                current_start_offset = Duration::ZERO;
                current_duration = next_duration;
                meter = LoudnessMeter::new(rate, channels);
                mix = next_fmt.mix();
                layout = next_layout;
                has_sound_check = next_sound_check;
                rate_matched = next_rate_matched;
                loudness = next.loudness;
                loudness_match = next_match;
                next_meter_publish = meter_publish_step;
                any = true;
                continue;
            }
            return Ok(Fed::NextTrackFormat {
                next,
                carry,
                b_offset,
                track_gen: next_gen,
            });
        }

        // Crossfade or AutoMix transition using buffered Track A tail + Track B head
        // (Track B is already matched to the active rate; channels are unchanged).
        let (_, ov_gain_a) = controls.effective_loudness();
        let ov_gain_b = controls.gain_for(next.loudness, next_match);
        let mut meter_b = LoudnessMeter::new(next_fmt.rate, next_fmt.channels);
        let tail_slice = tail_a.make_contiguous();
        let prepared = match &plan {
            Some(plan) => mixer::prepare_planned(
                tail_slice,
                rate,
                channels,
                &mut next.decoder,
                plan,
                ov_gain_a,
                ov_gain_b,
                Some(&mut meter_b),
            ),
            None => mixer::prepare_transition(
                tail_slice,
                rate,
                channels,
                track_frames_so_far as usize,
                &mut next.decoder,
                next.duration,
                next.mode,
                next.same_album,
                ov_gain_a,
                ov_gain_b,
                Some(&mut meter_b),
            ),
        };
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                log::warn!(
                    "lyra-audio: next track transition failed, finishing current track: {e}"
                );
                if plan.is_some() {
                    track_frames_so_far += (rest.len() / ch) as u64;
                    tail_a.extend(rest);
                    last = true;
                    continue;
                }
                let _ = flush_deque(
                    &mut tail_a,
                    &mut writer,
                    ch,
                    controls,
                    &mut prefill,
                    &mut segment_produced,
                );
                return Ok(Fed::End);
            }
        };
        if plan.is_some() {
            record(&meter);
        }
        tail_a.clear();

        if !prepared.a_prefix.is_empty()
            && !push_counted(
                &mut writer,
                &prepared.a_prefix,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            )
        {
            return Ok(Fed::End);
        }

        let overlap_start = segment_produced;
        let overlap_frames = (prepared.overlap.len() / ch) as u64;
        let overlap_end = overlap_start + overlap_frames;
        let flip_frame = overlap_start + prepared.flip_offset_in_overlap as u64;

        // The overlap holds each song below its own level by what separates its gain from the
        // higher one, which the RT thread makes up for while that song is the one being heard.
        let (mix_a, mix_b) = prepared
            .overlap_ref_db
            .map_or((0.0, 0.0), |db| (db - ov_gain_a, db - ov_gain_b));
        for (at_frame, mix_db, song_db) in [
            (overlap_start, mix_a, None),
            (flip_frame, mix_b, Some(ov_gain_b)),
            (overlap_end, 0.0, None),
        ] {
            let _ = gain_sched_tx.push(ScheduledGain {
                at_frame,
                mix_db,
                song_db,
            });
        }

        if overlap_frames > 0 {
            controls.push_overlap(Overlap {
                start: overlap_start,
                end: overlap_end,
                from_id: current_track_id.clone().unwrap_or_default(),
                to_id: next.track_id.clone(),
                mode: next.mode,
                transition: next_gen,
            });
        }
        controls.push_boundary(TrackBoundary {
            at_frame: flip_frame,
            b_offset: prepared.b_offset_at_flip,
            track_id: next.track_id.clone(),
            format: next_fmt,
            duration: next.duration,
            loudness: next.loudness,
            loudness_match: next_match,
        });

        if !prepared.overlap.is_empty()
            && !push_counted(
                &mut writer,
                &prepared.overlap,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            )
        {
            return Ok(Fed::End);
        }

        let next_id = (!next.track_id.is_empty()).then_some(next.track_id.clone());
        let next_duration = next.duration;
        // Stage Track B's initial predecoded loudness without leaking it into Track A.
        if let Some(lufs) = meter_b.integrated_lufs() {
            controls.update_measurement(
                next_gen,
                lufs,
                meter_b.peak(),
                meter_b.measured_secs(),
                MeasurementMeta {
                    mix: next_fmt.mix(),
                    layout: next_layout,
                    has_sound_check: next_sound_check,
                    rate_matched: next_rate_matched,
                },
            );
        }
        if !prepared.b_remainder.is_empty()
            && !push_counted(
                &mut writer,
                &prepared.b_remainder,
                ch,
                controls,
                &mut prefill,
                &mut segment_produced,
            )
        {
            return Ok(Fed::End);
        }
        decoder = next.decoder;
        decoder.loudness = next.loudness;
        decoder.set_loudness_match(next_match);
        track_frames_so_far = prepared.b_frames;
        current_track_id = next_id;
        decode_track_gen = next_gen;
        current_start_offset = Duration::ZERO;
        current_duration = next_duration;
        meter = meter_b;
        mix = next_fmt.mix();
        layout = next_layout;
        has_sound_check = next_sound_check;
        rate_matched = next_rate_matched;
        loudness = next.loudness;
        loudness_match = next_match;
        next_meter_publish = meter.measured_frames() + meter_publish_step;
        any = true;
    }

    if !any {
        return Err(Error::Source("empty audio track"));
    }
    Ok(Fed::End)
}

/// Wake the output worker once two quantums of PCM are ready. Nothing in the
/// realtime callback touches this state.
struct Prefill<'a> {
    left: usize,
    sent_any: bool,
    sync: &'a FeedSync,
}

/// Pushes every frame, waiting for room. False once playback stopped.
fn push(
    writer: &mut Producer<i32>,
    samples: &[i32],
    channels: usize,
    controls: &Controls,
    prefill: &mut Prefill<'_>,
) -> bool {
    let mut remaining = &samples[..samples.len() - samples.len() % channels];
    while !remaining.is_empty() {
        if controls.is_stopped() || writer.is_abandoned() {
            return false;
        }
        let fit = (writer.slots() / channels) * channels;
        let take = fit.min(remaining.len());
        if take > 0 {
            let (pushed, _) = writer.push_partial_slice(&remaining[..take]);
            let n = pushed.len();
            remaining = &remaining[n..];
            let written_frames = n / channels;
            if written_frames > 0 {
                if !prefill.sent_any {
                    prefill.sent_any = true;
                    prefill.sync.has_audio.store(true, Ordering::Release);
                }
                if prefill.left > 0 {
                    prefill.left = prefill.left.saturating_sub(written_frames);
                    if prefill.left == 0 {
                        prefill.sync.signal_ready(controls);
                    }
                }
            }
        }
        if !remaining.is_empty() {
            // With four seconds queued we can refill in batches. While paused,
            // resume()/stop() unpark this thread immediately.
            let ms = if controls.is_paused() { 1000 } else { 100 };
            thread::park_timeout(Duration::from_millis(ms));
        }
    }
    true
}

/// Lock-free state shared between PipeWire's RT process thread and the control loop.
struct RenderState {
    /// Shared with `Controls` so the position is always current.
    in_flight: Arc<InFlight>,
    last_reported: AtomicU64,
    ended: AtomicBool,
    drained: AtomicBool,
    error: AtomicU8,
    /// Output silence without consuming source frames (pausing).
    hold: AtomicBool,
    /// Once this is superseded there is only silence, also before the control loop sees it.
    request: crate::Request,
    /// Silent buffers queued since `hold` was set.
    held: AtomicU32,
    underruns: AtomicU32,
    sync: Arc<FeedSync>,
}

impl RenderState {
    fn new(sync: Arc<FeedSync>, controls: &Controls) -> Self {
        let in_flight = controls.in_flight.clone();
        in_flight.add_silence();
        Self {
            last_reported: AtomicU64::new(in_flight.submitted.load(Ordering::Acquire)),
            in_flight,
            ended: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            error: AtomicU8::new(ERR_NONE),
            hold: AtomicBool::new(false),
            request: controls.request.clone(),
            held: AtomicU32::new(0),
            underruns: AtomicU32::new(0),
            sync,
        }
    }

    fn set_error(&self, code: u8) {
        let _ = self
            .error
            .compare_exchange(ERR_NONE, code, Ordering::Release, Ordering::Relaxed);
    }

    fn report_progress(&self, controls: &Controls, underruns_seen: &mut u32, rate: u32) -> bool {
        let underruns = self.underruns.load(Ordering::Relaxed);
        // Silence still proves the device is processing buffers. The packet
        // source owns its timeout and may recover after the device deadline.
        let filled_silence = underruns != *underruns_seen;
        if filled_silence {
            log::warn!(
                "lyra-audio: buffer underrun ({} silent quantums at {rate} Hz)",
                underruns.wrapping_sub(*underruns_seen)
            );
            *underruns_seen = underruns;
        }
        let frames = self.in_flight.submitted.load(Ordering::Acquire);
        let submitted = self.last_reported.swap(frames, Ordering::Relaxed) != frames;
        let heard = controls.heard();
        if controls.advance_boundaries(heard) && !controls.is_stopped() {
            (controls.notify)();
        }
        controls.announce_overlap(heard);
        submitted || filled_silence
    }
}

type ReturnedRt = (
    Consumer<i32>,
    Consumer<ScheduledGain>,
    PendingGains,
    VocalReducer,
    EqFilter,
);

/// Owned exclusively by the RT `process` callback listener.
struct RtState {
    reader: Option<Consumer<i32>>,
    gain_sched_rx: Option<Consumer<ScheduledGain>>,
    pending_gains: PendingGains,
    returned: Rc<Cell<Option<ReturnedRt>>>,
    channels: usize,
    norm_rx: Consumer<LoudnessUpdate>,
    normalizer: GainNormalizer,
    sing_rx: Consumer<SingAlongSettings>,
    vocal_reducer: Option<VocalReducer>,
    sing_along_bypassed: Arc<AtomicBool>,
    eq_rx: Consumer<Option<PreparedEqualizer>>,
    eq: Option<EqFilter>,
    shared: Arc<RenderState>,
}

// Dropping the listener on the control thread after disconnect hands unconsumed PCM, pending gain
// transitions and both processors with their buffered frames, back for a new stream.
// No locks or messages on the RT path.
impl Drop for RtState {
    fn drop(&mut self) {
        if let (Some(reader), Some(gain_rx), Some(vocal), Some(eq)) = (
            self.reader.take(),
            self.gain_sched_rx.take(),
            self.vocal_reducer.take(),
            self.eq.take(),
        ) {
            let pending = std::mem::take(&mut self.pending_gains);
            self.returned
                .set(Some((reader, gain_rx, pending, vocal, eq)));
        }
    }
}

#[cfg(unix)]
/// Ensures the stream disconnects (stopping RT callbacks) before its listeners drop.
struct DisconnectGuard<'a, 'b>(&'a StreamBox<'b>);

#[cfg(unix)]
impl Drop for DisconnectGuard<'_, '_> {
    fn drop(&mut self) {
        let _ = self.0.disconnect();
    }
}

#[cfg(unix)]
/// Direct playback destinations only. Recording clients and monitor taps
/// are not sinks, and both stereo links normally share a single sink.
#[derive(Default)]
struct Routes {
    target: Option<String>,
    devices: Rc<devices::Found>,
    unlinking: HashSet<u32>,
    links: HashMap<u32, (u32, u32)>,
}

#[cfg(unix)]
impl Routes {
    fn add(&mut self, global: &GlobalObject<&spa::utils::dict::DictRef>) {
        let Some(props) = global.props else { return };
        if global.type_ == ObjectType::Link {
            let node = |key| props.get(key).and_then(|v| v.parse::<u32>().ok());
            if let (Some(from), Some(to)) = (node("link.output.node"), node("link.input.node")) {
                self.links.insert(global.id, (from, to));
            }
        }
    }

    fn remove(&mut self, id: u32) {
        self.devices.remove(id);
        self.links.remove(&id);
        self.unlinking.remove(&id);
    }

    // Only touch links sourced by this stream. Wait for the chosen sink
    // before pruning duplicates so a filter or unknown default is left alone.
    fn reconcile(&mut self, stream: u32, registry: &pw::registry::Registry) -> Result<bool> {
        if let Some(selected) = self.devices.selected(self.target.as_deref())
            && self
                .links
                .values()
                .any(|&(from, to)| from == stream && to == selected)
        {
            self.devices.playing(selected);
            for (&link, &(from, to)) in &self.links {
                if from == stream
                    && to != selected
                    && self.devices.is_sink(to)
                    && self.unlinking.insert(link)
                {
                    log::warn!(
                        "removing extra PipeWire link {link} from Lirel {stream} to sink {to}"
                    );
                    registry
                        .destroy_global(link)
                        .into_result()
                        .map_err(|e| Error::Output(format!("cannot unlink extra output: {e}")))?;
                }
            }
        } else if let Some(&(_, sink)) = self
            .links
            .values()
            .find(|&&(from, to)| from == stream && self.devices.is_sink(to))
        {
            // Metadata may be absent. Track the actual output even then.
            self.devices.playing(sink);
        }
        // Keep the last destination across link removals: PipeWire can
        // remove both links before announcing that their sink is gone.
        Ok(self.unlinking.is_empty())
    }
}

#[allow(clippy::too_many_arguments)]
fn render(
    rate: u32,
    channels: u8,
    precision: Option<u16>,
    output: Output,
    mut reader: Consumer<i32>,
    mut gain_sched_rx: Consumer<ScheduledGain>,
    sync: Arc<FeedSync>,
    controls: &Controls,
) -> Result<()> {
    #[cfg(unix)]
    let _ = precision;
    let mut current = output.clone();
    let mut pending_gains = PendingGains::default();
    let mut vocal_reducer = VocalReducer::new(rate, controls.sing_along());
    let mut eq = EqFilter::with_settings(rate, controls.equalizer().as_ref());
    loop {
        while output.bit_perfect && controls.is_paused() && !controls.is_stopped() {
            thread::park_timeout(Duration::from_millis(20));
        }
        if controls.is_stopped() {
            return Ok(());
        }
        let Some((description, remaining)) = render_stream(
            rate,
            channels,
            #[cfg(windows)]
            precision,
            current,
            reader,
            gain_sched_rx,
            pending_gains,
            vocal_reducer,
            eq,
            sync.clone(),
            controls,
        )?
        else {
            return Ok(());
        };
        (reader, gain_sched_rx, pending_gains, vocal_reducer, eq) = remaining;
        if let Some(description) = description {
            if output.bit_perfect {
                output.session.end(format!("{description} disconnected"));
            }
            *lock(&controls.disconnected) = Some(description);
            controls.paused.store(true, Ordering::Release);
            (controls.notify)();
        }
        while controls.is_paused() && !controls.is_stopped() {
            if controls.waiting.load(Ordering::Acquire) {
                controls.stopped.store(true, Ordering::Release);
                return Ok(());
            }
            thread::park();
        }
        if controls.is_stopped() {
            return Ok(());
        }
        current = still_connected(output.clone());
    }
}

/// `output` as it can be opened now: on the system default while its chosen device is gone.
/// Opening a device that is not there waits for it, then fails.
fn still_connected(output: Output) -> Output {
    match (&output.target, crate::output_devices()) {
        (Some(_), Ok(devices)) => without_missing(output, &devices),
        _ => output,
    }
}

fn without_missing(mut output: Output, devices: &[crate::OutputDevice]) -> Output {
    if output.bit_perfect {
        return output;
    }
    let gone = output.target.take_if(|target| {
        !devices
            .iter()
            .any(|d| d.node_name == *target && d.available)
    });
    if let Some(target) = gone {
        log::warn!("audio output {target} is not connected; playing on the system default");
    }
    output
}

type Interrupted = (Option<String>, ReturnedRt);

#[cfg(unix)]
fn connect_pipewire() -> Result<(
    pw::main_loop::MainLoopRc,
    pw::context::ContextRc,
    pw::core::CoreRc,
    pw::core::CoreRc,
)> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    // Separate PipeWire client for setting Props on our own node: calling
    // node.set_param on our own client-node over the same core marks that client
    // busy until the client-node replies over the same socket, deadlocking after
    // the first live update.
    let ctrl_core = context.connect_rc(None)?;
    Ok((mainloop, context, core, ctrl_core))
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn render_stream(
    rate: u32,
    channels: u8,
    output: Output,
    reader: Consumer<i32>,
    gain_sched_rx: Consumer<ScheduledGain>,
    pending_gains: PendingGains,
    mut vocal_reducer: VocalReducer,
    mut eq: EqFilter,
    sync: Arc<FeedSync>,
    controls: &Controls,
) -> Result<Option<Interrupted>> {
    let ch = usize::from(channels).max(1);
    let stride = ch * size_of::<i32>();
    let (mainloop, _context, core, ctrl_core) = match connect_pipewire() {
        Ok(pw) => pw,
        Err(err) => {
            // Let decoder errors win if playback fails before any audio is produced.
            while !sync.prefill_ready.load(Ordering::Acquire)
                && !sync.done.load(Ordering::Acquire)
                && !controls.is_stopped()
            {
                thread::park_timeout(Duration::from_millis(10));
            }
            if controls.is_stopped() || !sync.has_audio.load(Ordering::Acquire) {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let (wake_tx, wake_rx) = pw::channel::channel::<()>();
    let _wake = wake_rx.attach(mainloop.loop_(), |_| {});
    *lock(&controls.wake_tx) = Some(wake_tx);
    let _wake_guard = ResetOnDrop(&controls.wake_tx);
    let strict_rate = output.strict_rate || output.exclusive;
    // Otherwise an app that already plays keeps the device at its rate, and the song is resampled.
    let native = !output.keeps_rate && rates::allowed(&mainloop, &ctrl_core, rate)?;
    let mut props = properties! {
        "application.name" => "Lirel",
        "node.name" => NODE_NAME,
        "media.type" => "Audio",
        "media.category" => "Playback",
        "media.role" => "Music",
        "node.latency" => format!("{}/{rate}", latency_frames(rate)),
        // The player owns the stream volume; a session manager must not
        // restore an older one over it.
        "state.restore-props" => "false",
    };
    // Preserve bit-exact stereo routing; allow PipeWire to downmix surround streams
    // gracefully if the user switches to a stereo sink mid-track.
    if channels == 2 {
        props.insert("stream.dont-remix", "true");
    }
    if !output.keeps_rate {
        props.insert("node.rate", format!("1/{rate}"));
        if native {
            props.insert("node.force-rate", rate.to_string());
        }
    }
    if strict_rate {
        props.insert("resample.disable", "true");
    }
    if let Some(target) = output.target.as_deref() {
        if target.is_empty() || target.contains('\0') {
            return Err(Error::Output("invalid target".into()));
        }
        props.insert("target.object", target);
        props.insert("node.dont-fallback", "true");
        props.insert("node.dont-move", "true");
    }
    // Inactive until the initial volume is in place, so nothing plays at the
    // wrong level. RT_PROCESS runs the audio callback directly on PipeWire's
    // real-time data thread instead of hopping through this normal-priority loop.
    let mut flags = StreamFlags::AUTOCONNECT
        | StreamFlags::MAP_BUFFERS
        | StreamFlags::INACTIVE
        | StreamFlags::RT_PROCESS;
    if output.target.is_some() {
        flags |= StreamFlags::DONT_RECONNECT;
    }
    if output.exclusive {
        flags |= StreamFlags::EXCLUSIVE;
        props.insert("node.exclusive", "true");
    }
    let stream = StreamBox::new(&core, "Lirel", props)?;
    let mut norm_seen = controls.loudness_version.load(Ordering::Acquire);
    let (norm_enabled, norm_gain_db) = controls.effective_loudness();
    let mut normalizer = GainNormalizer::new(rate, norm_enabled, norm_gain_db);
    normalizer.set_linear(controls.loudness_linear());
    let (mut norm_tx, norm_rx) = RingBuffer::<LoudnessUpdate>::new(16);

    let mut sing_seen = controls.sing_along_version.load(Ordering::Acquire);
    vocal_reducer.set(controls.sing_along());
    controls
        .sing_along_bypassed
        .store(vocal_reducer.is_source_bypassed(ch), Ordering::Release);
    let (mut sing_tx, sing_rx) = RingBuffer::<SingAlongSettings>::new(16);

    let mut eq_seen = controls.equalizer_version.load(Ordering::Acquire);
    eq.set_prepared(controls.prepared_equalizer().as_ref());
    let (mut eq_tx, eq_rx) = RingBuffer::<Option<PreparedEqualizer>>::new(16);

    let shared = Arc::new(RenderState::new(sync, controls));

    // Main-loop listener only: param_changed and drained run on this thread.
    let _ctrl_listener = stream
        .add_local_listener_with_user_data(shared.clone())
        .param_changed(move |_, s, id, param| {
            if id == spa::param::ParamType::Format.as_raw()
                && let Some(pod) = param
            {
                let mut fmt = AudioInfoRaw::new();
                if fmt.parse(pod).is_err()
                    || fmt.rate() != rate
                    || fmt.channels() != u32::from(channels)
                    || fmt.format() != AudioFormat::S32LE
                {
                    s.set_error(ERR_FORMAT);
                }
            }
        })
        .drained(|_, s| s.drained.store(true, Ordering::Release))
        .register()?;

    // Separate listener for the RT `process` callback so its `&mut RtState` is
    // accessed exclusively from PipeWire's data-loop thread.
    let returned = Rc::new(Cell::new(None));
    let rt_state = RtState {
        reader: Some(reader),
        gain_sched_rx: Some(gain_sched_rx),
        pending_gains,
        returned: returned.clone(),
        channels: ch,
        norm_rx,
        normalizer,
        sing_rx,
        vocal_reducer: Some(vocal_reducer),
        sing_along_bypassed: controls.sing_along_bypassed.clone(),
        eq_rx,
        eq: Some(eq),
        shared: shared.clone(),
    };
    let _rt_listener = stream
        .add_local_listener_with_user_data(rt_state)
        .process(move |stream, rt| {
            let s = &rt.shared;
            if s.ended.load(Ordering::Acquire) || s.error.load(Ordering::Acquire) != ERR_NONE {
                return;
            }
            let mut delay = Duration::ZERO;
            if let Ok(time) = stream.time() {
                let clock = time.rate();
                if clock.denom > 0 {
                    let ticks = time.delay().max(0) as f64;
                    delay = Duration::try_from_secs_f64(
                        ticks * f64::from(clock.num) / f64::from(clock.denom),
                    )
                    .unwrap_or_default();
                }
                // The negotiated stream format alone does not tell us the graph clock.
                if strict_rate
                    && clock.num > 0
                    && clock.denom > 0
                    && u64::from(clock.num) * u64::from(rate) != u64::from(clock.denom)
                {
                    s.set_error(ERR_CLOCK);
                    return;
                }
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else {
                s.set_error(ERR_PLANE);
                return;
            };
            let Some(dst) = data.data() else {
                s.set_error(ERR_UNMAPPED);
                return;
            };
            let capacity = dst.len() / stride;
            let n = if requested == 0 {
                capacity
            } else {
                requested.min(capacity)
            };
            let chunk_size = (n * stride) as u32;
            // Apply any queued live Sound Check, Sing-Along, and EQ updates before writing samples.
            if let Some(gain_rx) = rt.gain_sched_rx.as_mut() {
                update_gains(
                    &mut rt.norm_rx,
                    gain_rx,
                    &mut rt.pending_gains,
                    &mut rt.normalizer,
                );
            }
            let vocal = rt
                .vocal_reducer
                .as_mut()
                .expect("vocal reducer lives until disconnect");
            let mut latest_sing = None;
            while let Ok(next_sing) = rt.sing_rx.pop() {
                latest_sing = Some(next_sing);
            }
            if let Some(next_sing) = latest_sing {
                vocal.set(next_sing);
                rt.sing_along_bypassed
                    .store(vocal.is_source_bypassed(rt.channels), Ordering::Relaxed);
            }
            let mut latest_eq = None;
            while let Ok(next_eq) = rt.eq_rx.pop() {
                latest_eq = Some(next_eq);
            }
            let eq = rt.eq.as_mut().expect("equalizer lives until disconnect");
            if let Some(next_eq) = latest_eq {
                eq.set_prepared(next_eq.as_ref());
            }
            if s.hold.load(Ordering::Acquire) || s.request.is_superseded() {
                // Pausing: PipeWire drops the buffers still queued when the
                // stream goes inactive, so let those be silence.
                dst[..n * stride].fill(0);
                write_chunk(data, stride, chunk_size);
                s.in_flight.add_silence();
                s.held.fetch_add(1, Ordering::Release);
                return;
            }
            let reader = rt.reader.as_mut().expect("reader lives until disconnect");
            let available = reader.slots() / rt.channels;
            let finished = s.sync.done.load(Ordering::Acquire);
            if available < vocal.frames_needed(n, rt.channels) && !finished {
                // Transient decoder/network stall: output silence without consuming
                // a partial quantum so we do not glitch mid-buffer or abort the track.
                dst[..n * stride].fill(0);
                write_chunk(data, stride, chunk_size);
                s.in_flight.add_silence();
                s.underruns.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let frame_cursor = s.in_flight.submitted.load(Ordering::Relaxed);
            let written_frames = render_frames(
                reader,
                rt.channels,
                frame_cursor,
                finished,
                &mut rt.pending_gains,
                &mut rt.normalizer,
                vocal,
                eq,
                &mut dst[..n * stride],
            );
            rt.sing_along_bypassed
                .store(vocal.is_source_bypassed(rt.channels), Ordering::Relaxed);
            // PipeWire can defer a short final chunk by a whole graph cycle.
            // Complete the last quantum with silence, outside the source frames.
            dst[written_frames * stride..n * stride].fill(0);
            write_chunk(data, stride, chunk_size);
            if written_frames > 0 {
                let length = crate::frames_time(written_frames as u64, rate);
                s.in_flight
                    .add(written_frames as u64, length, delay + length);
            }
            if s.sync.done.load(Ordering::Acquire)
                && reader.slots() < rt.channels
                && vocal.held_frames() == 0
            {
                s.ended.store(true, Ordering::Release);
            }
        })
        .register()?;

    // Our own node, found via ctrl_core's registry, takes the volume as a Props
    // param: pipewire-rs 0.10.1's Stream::set_control omits the variadic terminator.
    let registry = ctrl_core.get_registry_rc()?;
    let nodes: Rc<RefCell<Vec<GlobalObject<PropertiesBox>>>> = Rc::default();
    let found = nodes.clone();
    let lost = Rc::new(std::cell::OnceCell::new());
    let loss = lost.clone();
    let audio = shared.clone();
    let devices = devices::Found::watching(move |description| {
        audio.hold.store(true, Ordering::Release);
        devices::invalidate_cache();
        let _ = loss.set(description);
    });
    let routes = Rc::new(RefCell::new(Routes {
        devices: Rc::new(devices),
        target: output.target,
        ..Routes::default()
    }));
    let weak = registry.downgrade();
    let added = routes.clone();
    let removed = routes.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global_remove(move |id| removed.borrow_mut().remove(id))
        .global(move |global| {
            devices::on_global(global, &added.borrow().devices, &weak);
            added.borrow_mut().add(global);
            if global.type_ == ObjectType::Node
                && global.props.and_then(|p| p.get("node.name")) == Some(NODE_NAME)
            {
                found.borrow_mut().push(global.to_owned());
            }
        })
        .register();
    let synced = Rc::new(Cell::new(None));
    let sync_done = synced.clone();
    let _core_listener = ctrl_core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE {
                sync_done.set(Some(seq.seq()));
            }
        })
        .register();

    let bytes = format_pod(rate, channels, output.surround_rear_51)?;
    let pod =
        Pod::from_bytes(&bytes).ok_or_else(|| Error::Output("invalid audio format".into()))?;
    stream.connect(spa::utils::Direction::Output, None, flags, &mut [pod])?;
    // Declared after the listeners so it drops first, disconnecting the stream
    // before `_rt_listener` is removed.
    let _disconnect = DisconnectGuard(&stream);

    let mut node: Option<Node> = None;
    let mut volume_applied = None;
    // Set once the first volume has reached the node (a core round trip).
    let mut ready_seq = None;
    let mut ready = false;
    // One more round trip after `ready` delivers every output's details, for the device list.
    let mut devices_seq = None;
    let mut devices_known = false;
    let mut last_progress = Instant::now();
    let mut active = false;
    let mut hold_since = Instant::now();
    let mut draining = false;
    let mut underruns_seen = 0u32;
    loop {
        if controls.is_stopped() {
            return Ok(None);
        }
        if !active
            && shared.sync.done.load(Ordering::Acquire)
            && !shared.sync.has_audio.load(Ordering::Acquire)
        {
            return Ok(None);
        }
        let id = stream.node_id();
        let routed = routes.borrow_mut().reconcile(id, &registry)?;
        if node.is_none()
            && let Some(global) = nodes.borrow().iter().find(|g| g.id == id)
        {
            node = Some(registry.bind::<Node, _>(global)?);
        }
        if let Some(node) = &node {
            let want = controls.volume();
            if volume_applied != Some(want) {
                let bytes = volume::props_pod(crate::volume_gain(want), ch)?;
                let pod = Pod::from_bytes(&bytes)
                    .ok_or_else(|| Error::Output("invalid volume".into()))?;
                node.set_param(spa::param::ParamType::Props, 0, pod);
                volume_applied = Some(want);
                if ready_seq.is_none() {
                    ready_seq = Some(ctrl_core.sync(0)?.seq());
                }
            }
        }
        if !ready && ready_seq.is_some() && synced.get() == ready_seq {
            ready = true;
            last_progress = Instant::now();
            devices_seq = Some(ctrl_core.sync(0)?.seq());
        }
        if !devices_known && devices_seq.is_some() && synced.get() == devices_seq {
            devices_known = true;
            routes.borrow().devices.enable_cache_publishing();
        }
        let norm_ver = controls.loudness_version.load(Ordering::Acquire);
        if norm_ver != norm_seen && norm_tx.push(controls.loudness_update_for_rt()).is_ok() {
            norm_seen = norm_ver;
        }
        let sing_ver = controls.sing_along_version.load(Ordering::Acquire);
        if sing_ver != sing_seen && sing_tx.push(controls.sing_along()).is_ok() {
            sing_seen = sing_ver;
        }
        let version = controls.equalizer_version.load(Ordering::Acquire);
        if version != eq_seen && eq_tx.push(controls.prepared_equalizer()).is_ok() {
            eq_seen = version;
        }
        let prefilled = shared.sync.prefill_ready.load(Ordering::Acquire)
            || shared.sync.done.load(Ordering::Acquire);
        let play = ready && prefilled && !controls.is_paused();
        if !draining {
            if play {
                // Keep the decoder and stream alive, withholding samples only
                // until PipeWire acknowledges the duplicate link removal.
                shared.hold.store(!routed, Ordering::Release);
                if !active {
                    stream.set_active(true)?;
                    active = true;
                    last_progress = Instant::now();
                }
            } else if active {
                // Two silent buffers cover what deactivation discards.
                if !shared.hold.load(Ordering::Acquire) {
                    shared.held.store(0, Ordering::Release);
                    shared.hold.store(true, Ordering::Release);
                    hold_since = Instant::now();
                }
                if shared.held.load(Ordering::Acquire) >= 2 || hold_since.elapsed() > HOLD_TIMEOUT {
                    stream.set_active(false)?;
                    active = false;
                }
            }
        }
        // Control changes (stop/pause/resume/volume/EQ/prefill) wake the loop immediately via
        // `wake_tx`, so an inactive paused loop needs only a slow fallback tick. The position comes
        // straight from the callback, so a playing one only has to be quick around song changes.
        let changing = shared.sync.done.load(Ordering::Acquire) || controls.has_pending_change();
        let poll = if !ready || (active && changing) {
            Duration::from_millis(20)
        } else if active {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        };
        if mainloop.loop_().iterate(Timeout::Finite(poll)) < 0 {
            return Err(Error::Output("PipeWire loop failed".into()));
        }
        if let Some(description) = lost.get() {
            drop(_disconnect);
            drop(_rt_listener);
            shared.report_progress(controls, &mut underruns_seen, rate);
            let reader = returned.take().expect("listener returned the reader");
            return Ok(Some((Some(description.clone()), reader)));
        }
        if devices_known {
            routes.borrow().devices.sync_cache();
        }
        if let Some(err) = error_message(shared.error.load(Ordering::Acquire)) {
            return Err(Error::Output(err.into()));
        }
        match stream.state() {
            StreamState::Error(err) => return Err(Error::Output(err)),
            StreamState::Unconnected => return Err(Error::Output("device disconnected".into())),
            _ => {}
        }
        if shared.report_progress(controls, &mut underruns_seen, rate) {
            last_progress = Instant::now();
        }
        if shared.drained.load(Ordering::Acquire) {
            return Ok(None);
        }
        if shared.ended.load(Ordering::Acquire) && !draining && active {
            stream.flush(true)?;
            draining = true;
        }
        if (active || !ready) && last_progress.elapsed() > TIMEOUT {
            return Err(Error::Output(if ready {
                format!("no progress at {rate} Hz; check device availability and other streams")
            } else {
                "PipeWire did not set up the stream".into()
            }));
        }
    }
}

/// Renders up to `dst.len() / (channels * 4)` frames through Sing-Along and the equalizer.
/// `output_frame` is the source position of the first frame of `dst`; Sing-Along may read ahead
/// of it. `finished` means that the reader gets no more frames.
#[allow(clippy::too_many_arguments)]
fn render_frames(
    reader: &mut Consumer<i32>,
    channels: usize,
    output_frame: u64,
    finished: bool,
    pending_gains: &mut PendingGains,
    normalizer: &mut GainNormalizer,
    vocal_reducer: &mut VocalReducer,
    eq: &mut EqFilter,
    dst: &mut [u8],
) -> usize {
    let source_frame = output_frame + vocal_reducer.held_frames() as u64;
    let rendered = render_vocals(
        reader,
        channels,
        source_frame,
        finished,
        pending_gains,
        normalizer,
        vocal_reducer,
        dst,
    );
    let stride = channels * size_of::<i32>();
    eq.process_le_bytes(&mut dst[..rendered * stride], channels);
    rendered
}

/// Feed normalized source frames through the stereo look-ahead before EQ.
#[allow(clippy::too_many_arguments)]
fn render_vocals(
    reader: &mut Consumer<i32>,
    channels: usize,
    mut source_frame: u64,
    finished: bool,
    pending: &mut PendingGains,
    normalizer: &mut GainNormalizer,
    vocal: &mut VocalReducer,
    dst: &mut [u8],
) -> usize {
    const BLOCK: usize = 64;
    let mut written = 0;
    if channels == 2 {
        let mut input = [0u8; BLOCK * 8];
        let slots = dst.as_chunks_mut::<8>().0;
        while written < slots.len() && vocal.buffering() {
            let wanted = vocal.frames_wanted().min(BLOCK);
            let read = render_pcm_scheduled(
                reader,
                channels,
                source_frame,
                pending,
                normalizer,
                vocal,
                &mut input[..wanted * 8],
            );
            for pair in input[..read * 8].as_chunks::<8>().0 {
                let (left, right) = pair.split_at(4);
                vocal.push([
                    i32::from_le_bytes(left.try_into().unwrap()),
                    i32::from_le_bytes(right.try_into().unwrap()),
                ]);
            }
            source_frame += read as u64;
            let ended = finished && reader.slots() < channels;
            let before = written;
            for slot in &mut slots[written..] {
                let Some([l, r]) = vocal.pop(ended) else {
                    break;
                };
                slot[..4].copy_from_slice(&l.to_le_bytes());
                slot[4..].copy_from_slice(&r.to_le_bytes());
                written += 1;
            }
            if written == before && read == 0 {
                return written;
            }
        }
        if written == slots.len() {
            return written;
        }
    }
    written
        + render_pcm_scheduled(
            reader,
            channels,
            source_frame,
            pending,
            normalizer,
            vocal,
            &mut dst[written * channels * 4..],
        )
}

/// Renders up to `dst.len() / (channels * 4)` source frames while executing any frame-accurate
/// [`ScheduledGain`] events at their exact sample boundary inside the quantum.
fn render_pcm_scheduled(
    reader: &mut Consumer<i32>,
    channels: usize,
    mut frame_cursor: u64,
    pending_gains: &mut PendingGains,
    normalizer: &mut GainNormalizer,
    vocal_reducer: &mut VocalReducer,
    dst: &mut [u8],
) -> usize {
    let stride = channels * size_of::<i32>();
    let total_frames = (reader.slots() / channels).min(dst.len() / stride);
    let mut rendered = 0usize;

    while rendered < total_frames {
        // Apply all scheduled gain transitions due at or before the current frame.
        while pending_gains
            .peek()
            .is_some_and(|ev| ev.at_frame <= frame_cursor)
        {
            if let Some(ev) = pending_gains.pop() {
                match ev.song_db {
                    Some(song_db) => normalizer.next_song(song_db, ev.mix_db),
                    None => normalizer.set_mix(ev.mix_db),
                }
            }
        }
        let remaining = total_frames - rendered;
        let run_frames = match pending_gains.peek() {
            Some(ev) if ev.at_frame < frame_cursor + remaining as u64 => {
                (ev.at_frame - frame_cursor) as usize
            }
            _ => remaining,
        };
        if run_frames == 0 {
            continue;
        }
        let out_slice = &mut dst[rendered * stride..(rendered + run_frames) * stride];
        let done = render_pcm(reader, channels, normalizer, vocal_reducer, out_slice);
        rendered += done;
        frame_cursor += done as u64;
        if done < run_frames {
            break;
        }
    }
    rendered
}

fn render_pcm(
    reader: &mut Consumer<i32>,
    channels: usize,
    normalizer: &mut GainNormalizer,
    vocal_reducer: &mut VocalReducer,
    dst: &mut [u8],
) -> usize {
    let stride = channels * size_of::<i32>();
    let count = (reader.slots() / channels).min(dst.len() / stride);
    let Ok(chunk) = reader.read_chunk(count * channels) else {
        return 0;
    };
    let (first, second) = chunk.as_slices();
    let norm_active = !normalizer.is_bypassed();
    let vocal_active =
        vocal_reducer.needs_processing(channels) && (channels != 2 || !vocal_reducer.buffering());
    if channels == 2 && first.len().is_multiple_of(2) {
        let (head, tail) = dst[..count * stride].split_at_mut((first.len() / 2) * stride);
        for (samples, output) in [(first, head), (second, tail)] {
            let frames = samples.as_chunks::<2>().0;
            let slots = output.as_chunks_mut::<8>().0;
            if !norm_active && !vocal_active {
                for (&[l, r], slot) in frames.iter().zip(slots) {
                    *slot = (u64::from(l as u32) | (u64::from(r as u32) << 32)).to_le_bytes();
                }
            } else {
                for (&frame, slot) in frames.iter().zip(slots) {
                    let mut f = frame;
                    if norm_active {
                        f = normalizer.process_stereo_frame(f);
                    }
                    if vocal_active {
                        vocal_reducer.observe(f);
                    }
                    *slot = (u64::from(f[0] as u32) | (u64::from(f[1] as u32) << 32)).to_le_bytes();
                }
            }
        }
    } else {
        debug_assert!(channels <= MAX_CHANNELS);
        let mut out_offset = 0;
        let mut scratch = [0i32; MAX_CHANNELS];
        let mut write_frame = |frame: &[i32]| {
            scratch[..channels].copy_from_slice(frame);
            if norm_active {
                normalizer.process_channels(&mut scratch[..channels], channels);
            }
            if vocal_active {
                if channels == 2 {
                    vocal_reducer.observe([scratch[0], scratch[1]]);
                } else {
                    vocal_reducer.process_channels(&mut scratch[..channels], channels);
                }
            }
            for &sample in &scratch[..channels] {
                dst[out_offset..out_offset + 4].copy_from_slice(&sample.to_le_bytes());
                out_offset += 4;
            }
        };
        let first_whole = first.len() - first.len() % channels;
        for frame in first[..first_whole].chunks_exact(channels) {
            write_frame(frame);
        }
        let rem = first.len() - first_whole;
        let second_start = if rem > 0 {
            let need = channels - rem;
            let mut joined = [0i32; MAX_CHANNELS];
            joined[..rem].copy_from_slice(&first[first_whole..]);
            joined[rem..channels].copy_from_slice(&second[..need]);
            write_frame(&joined[..channels]);
            need
        } else {
            0
        };
        for frame in second[second_start..].chunks_exact(channels) {
            write_frame(frame);
        }
    }
    chunk.commit_all();
    count
}

#[cfg(unix)]
fn format_pod(rate: u32, channels: u8, surround_rear_51: bool) -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S32LE);
    info.set_rate(rate);
    info.set_channels(u32::from(channels));
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    match channels {
        2 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        }
        6 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            position[2] = spa::sys::SPA_AUDIO_CHANNEL_FC;
            position[3] = spa::sys::SPA_AUDIO_CHANNEL_LFE;
            if surround_rear_51 {
                position[4] = spa::sys::SPA_AUDIO_CHANNEL_RL;
                position[5] = spa::sys::SPA_AUDIO_CHANNEL_RR;
            } else {
                position[4] = spa::sys::SPA_AUDIO_CHANNEL_SL;
                position[5] = spa::sys::SPA_AUDIO_CHANNEL_SR;
            }
        }
        8 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            position[2] = spa::sys::SPA_AUDIO_CHANNEL_FC;
            position[3] = spa::sys::SPA_AUDIO_CHANNEL_LFE;
            position[4] = spa::sys::SPA_AUDIO_CHANNEL_RL;
            position[5] = spa::sys::SPA_AUDIO_CHANNEL_RR;
            position[6] = spa::sys::SPA_AUDIO_CHANNEL_SL;
            position[7] = spa::sys::SPA_AUDIO_CHANNEL_SR;
        }
        _ => {
            return Err(Error::Output(format!(
                "unsupported channel count {channels}"
            )));
        }
    }
    info.set_position(position);
    let value = Value::Object(spa::pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties: info.into(),
    });
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &value)
        .map_err(|_| Error::Output("cannot serialize audio format".into()))?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Equalizer, Mix, TransitionMode};

    #[test]
    fn bit_perfect_device_failures_are_output_errors() {
        let refuse = |err| {
            let output = Output::default();
            let shown = output.session.refuse(err).to_string();
            // What follows by itself gets the same answer.
            let next = output.session.device(|| Ok("dac".into())).unwrap_err();
            assert_eq!(next.to_string(), shown);
            shown
        };
        let io = std::io::Error::other("no threads left");
        assert_eq!(refuse(io.into()), "output: file: no threads left");
        assert_eq!(refuse(Error::Output("busy".into())), "output: busy");
    }

    #[test]
    fn a_bit_perfect_session_keeps_its_device_until_that_is_lost() {
        let first = Output::default();
        let device = |output: &Output, now: &str| {
            let found = output.session.device(|| Ok(now.to_owned()));
            found.map_err(|err| err.to_string())
        };
        // Finding none keeps none.
        let none = || Err(Error::Output("no output".into()));
        assert!(first.session.device(none).is_err());
        assert_eq!(device(&first, "dac").unwrap(), "dac");
        // The next song, after the system default changed.
        let next = first.clone();
        assert_eq!(device(&next, "speakers").unwrap(), "dac");
        assert_eq!(next.session.current().as_deref(), Some("dac"));
        assert!(!next.session.has_ended());

        first.session.end("DAC disconnected".into());
        assert!(next.session.has_ended());
        assert_eq!(next.session.current(), None);
        first.session.end("something after it".into());
        let refused = device(&next, "speakers").unwrap_err();
        assert_eq!(refused, "output: DAC disconnected");
        // One that the user starts.
        assert_eq!(device(&Output::default(), "speakers").unwrap(), "speakers");
    }

    #[test]
    fn a_chosen_device_that_is_gone_is_left_for_the_default() {
        let device = |name: &str, available| crate::OutputDevice {
            node_name: name.into(),
            description: String::new(),
            is_default: false,
            kind: crate::DeviceKind::Usb,
            available,
            channels: 2,
            surround_rear_51: false,
        };
        let output = Output {
            target: Some("dac".into()),
            ..Output::default()
        };
        let target = |devices: &[_]| without_missing(output.clone(), devices).target;
        assert_eq!(target(&[device("dac", true)]).as_deref(), Some("dac"));
        assert_eq!(target(&[device("dac", false)]), None);
        assert_eq!(target(&[device("speaker", true)]), None);
    }

    #[test]
    fn prefill_signals_once_even_when_a_block_is_larger_than_the_ring() {
        let (mut writer, mut reader) = RingBuffer::new(4 * 2);
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let controls = Controls::new(&Output::default(), fmt, None, None);
        let sync = FeedSync::new(false);
        let mut prefill = Prefill {
            left: 3,
            sent_any: false,
            sync: &sync,
        };
        assert!(push(&mut writer, &[1, 1, 1, 1], 2, &controls, &mut prefill));
        assert!(sync.has_audio.load(Ordering::Acquire));
        assert!(!sync.prefill_ready.load(Ordering::Acquire));
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                push(
                    &mut writer,
                    &[2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
                    2,
                    &controls,
                    &mut prefill,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !sync.prefill_ready.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "prefill did not signal");
                thread::park_timeout(Duration::from_millis(5));
            }
            reader.read_chunk(4 * 2).unwrap().commit_all();
            worker.thread().unpark();
            assert!(worker.join().unwrap());
        });
        assert_eq!(reader.slots(), 3 * 2);
        assert!(sync.prefill_ready.load(Ordering::Acquire));
    }

    #[test]
    fn render_pcm_preserves_channel_order_through_ring_wrap() {
        const STRIDE: usize = 2 * size_of::<i32>();
        let input = [[i32::MIN, 11], [27, i32::MAX], [0, -57], [-81, 1]];
        let settings = Equalizer {
            preamp_db: -3.0,
            auto_preamp: false,
            bands_db: [6.0; 10],

            parametric: Default::default(),
        };
        for active in [false, true] {
            let (mut writer, mut reader) = RingBuffer::new(5 * 2);
            writer.push_entire_slice(&[0; 4]).unwrap();
            reader.read_chunk(4).unwrap().commit_all();
            writer.push_entire_slice(input.as_flattened()).unwrap();

            let mut norm = GainNormalizer::new(192_000, false, 0.0);
            let mut vr = VocalReducer::new(192_000, SingAlongSettings::default());
            let mut eq = EqFilter::new(192_000);
            eq.set(active.then_some(&settings));
            let mut reference = EqFilter::new(192_000);
            reference.set(active.then_some(&settings));
            let mut expected = input;
            reference.process(expected.as_flattened_mut());
            let mut output = [0xaa; 5 * STRIDE];

            let written = render_frames(
                &mut reader,
                2,
                0,
                true,
                &mut PendingGains::default(),
                &mut norm,
                &mut vr,
                &mut eq,
                &mut output,
            );
            assert_eq!(written, 4);
            let expected: Vec<_> = expected
                .as_flattened()
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect();
            assert_eq!(output[..4 * STRIDE], expected);
            assert_eq!(output[4 * STRIDE..], [0xaa; STRIDE]);
            assert!(reader.is_empty());
        }
    }

    #[test]
    fn render_pcm_preserves_six_channel_order_through_ring_wrap() {
        const CH: usize = 6;
        const STRIDE: usize = CH * size_of::<i32>();
        let input: [[i32; CH]; 3] = [
            [10, -20, 30, -40, 50, -60],
            [i32::MAX, i32::MIN, 1, -1, 2, -2],
            [100, 200, 300, 400, 500, 600],
        ];
        let settings = Equalizer {
            preamp_db: -2.0,
            auto_preamp: false,
            bands_db: [4.0; 10],

            parametric: Default::default(),
        };
        for active in [false, true] {
            let (mut writer, mut reader) = RingBuffer::new(4 * CH);
            writer.push_entire_slice(&[0; 2 * CH]).unwrap();
            reader.read_chunk(2 * CH).unwrap().commit_all();
            writer.push_entire_slice(input.as_flattened()).unwrap();

            let mut norm = GainNormalizer::new(48_000, false, 0.0);
            let mut vr = VocalReducer::new(48_000, SingAlongSettings::default());
            let mut eq = EqFilter::new(48_000);
            eq.set(active.then_some(&settings));
            let mut reference = EqFilter::new(48_000);
            reference.set(active.then_some(&settings));
            let mut expected = input;
            reference.process_channels(expected.as_flattened_mut(), CH);
            let mut output = [0xaa; 4 * STRIDE];

            let written = render_frames(
                &mut reader,
                CH,
                0,
                true,
                &mut PendingGains::default(),
                &mut norm,
                &mut vr,
                &mut eq,
                &mut output,
            );
            assert_eq!(written, 3);
            let expected: Vec<_> = expected
                .as_flattened()
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect();
            assert_eq!(output[..3 * STRIDE], expected);
            assert_eq!(output[3 * STRIDE..], [0xaa; STRIDE]);
            assert!(reader.is_empty());
        }
    }

    #[test]
    #[ignore = "release microbenchmark"]
    fn render_throughput() {
        const STRIDE: usize = 2 * size_of::<i32>();
        const FRAMES: usize = 4096;
        const ITERATIONS: usize = 2_000;
        let input = [[123_456, -654_321]; FRAMES];
        let mut dst = [0; FRAMES * STRIDE];
        let (mut writer, mut reader) = RingBuffer::new((FRAMES + 31) * 2);
        let mut norm = GainNormalizer::new(192_000, false, 0.0);
        let mut vr = VocalReducer::new(192_000, SingAlongSettings::default());
        let mut pending = PendingGains::default();
        for active in [false, true] {
            let settings = Equalizer {
                preamp_db: -6.0,
                auto_preamp: false,
                bands_db: [3.0; 10],

                parametric: Default::default(),
            };
            let mut eq = EqFilter::with_settings(192_000, active.then_some(&settings));
            let cpu_ns = || {
                thread::sleep(Duration::from_millis(1));
                std::fs::read_to_string("/proc/thread-self/schedstat")
                    .unwrap()
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
            };
            let mut result = [0.0; 5];
            for elapsed in &mut result {
                let start = cpu_ns();
                for _ in 0..ITERATIONS {
                    writer
                        .push_entire_slice(std::hint::black_box(input.as_flattened()))
                        .unwrap();
                    let n = render_frames(
                        &mut reader,
                        2,
                        0,
                        false,
                        &mut pending,
                        &mut norm,
                        &mut vr,
                        &mut eq,
                        &mut dst,
                    );
                    assert_eq!(n, FRAMES);
                    std::hint::black_box(&dst);
                }
                *elapsed = (cpu_ns() - start) as f64 / (1000 * ITERATIONS) as f64;
            }
            result.sort_by(f64::total_cmp);
            println!("render 4096 frames (EQ {active}): {:.2} us CPU", result[2]);
        }
    }

    const BLEND_SECS: usize = 40;

    /// Forty seconds at 120 beats a minute, all of it equally loud.
    fn beat_song(rate: u32, hz: f64) -> Vec<i32> {
        const BEAT: f64 = 0.5;
        (0..BLEND_SECS * rate as usize)
            .flat_map(|i| {
                let t = i as f64 / f64::from(rate);
                let kick = (-(t % BEAT) * 20.0).exp() * (t % BEAT * 380.0).sin();
                let x = (t * hz * std::f64::consts::TAU).sin() * 0.2 + kick * 0.5;
                [(x * 2e9) as i32, (x * 1.9e9) as i32]
            })
            .collect()
    }

    /// Everything the output gets when `a` is followed by `b` with AutoMix.
    fn play_blend(rate: u32, a: &[i32], b: Decoder) -> (Vec<i32>, Controls) {
        play_blend_with_sound_check(rate, a, b, false, false)
    }

    fn play_blend_with_sound_check(
        rate: u32,
        a: &[i32],
        b: Decoder,
        a_sound_check: bool,
        b_sound_check: bool,
    ) -> (Vec<i32>, Controls) {
        let analysis = || {
            let beats: Vec<f64> = (0..BLEND_SECS * 2).map(|k| k as f64 * 0.5).collect();
            Arc::new(lyra_core::SongAnalysis {
                mixable: true,
                duration: BLEND_SECS as f64,
                bars: beats.iter().copied().step_by(4).collect(),
                phrases: beats.iter().copied().step_by(16).collect(),
                beats,
                loudness: vec![-10.0; BLEND_SECS * 2],
                ..Default::default()
            })
        };
        let duration = Some(Duration::from_secs(BLEND_SECS as u64));
        let bytes = crate::mixer::tests::wav_32bit_stereo(rate, a);
        let decoder = Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false)
            .unwrap()
            .with_sound_check(a_sound_check);
        let controls = Controls::new(
            &Output::default(),
            decoder.format(),
            Some("a".into()),
            duration,
        );
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: b.with_sound_check(b_sound_check),
            mode: lyra_core::TransitionMode::AutoMix,
            same_album: false,
            duration,
            loudness: None,
            analyses: Some((analysis(), analysis())),
        });
        let (writer, mut reader) = RingBuffer::new(BUFFER_SECONDS * rate as usize * 2);
        let (gains, _gains) = RingBuffer::new(32);
        let sync = FeedSync::new(false);
        let mut played: Vec<i32> = Vec::new();
        thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                feed(
                    decoder,
                    writer,
                    gains,
                    &controls,
                    Vec::new(),
                    true,
                    0,
                    Some("a".into()),
                    0,
                    Duration::ZERO,
                    duration,
                    None,
                    rate,
                    2,
                    &sync,
                )
            });
            // Plays from a full buffer, as the output does.
            while !feeder.is_finished() || reader.slots() > 0 {
                if feeder.is_finished() || reader.slots() > 3 * rate as usize * 2 {
                    let chunk = reader.read_chunk(reader.slots()).unwrap();
                    let keep = chunk.len() / 2;
                    let keep = if feeder.is_finished() {
                        chunk.len()
                    } else {
                        keep - keep % 2
                    };
                    let (x, y) = chunk.as_slices();
                    played.extend(x.iter().chain(y).take(keep));
                    chunk.commit(keep);
                    feeder.thread().unpark();
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(matches!(feeder.join().unwrap(), Ok(Fed::End)));
        });
        (played, controls)
    }

    #[test]
    fn a_planned_blend_leaves_every_other_sample_as_it_was() {
        const RATE: u32 = 44_100;
        let (a, b) = (beat_song(RATE, 330.0), beat_song(RATE, 440.0));
        let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, &b);
        let next =
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap();
        let (played, controls) = play_blend_with_sound_check(RATE, &a, next, true, false);

        // Eight bars at one tempo, ending with the first song.
        let start = 24 * RATE as usize * 2;
        let end = 40 * RATE as usize * 2;
        assert!(played[..start] == a[..start], "before the blend");
        assert!(played[end..] == b[end - start..], "after the blend");
        assert!(played[start..end] != a[start..end]);

        // Halfway, the second song takes over, eight seconds into it.
        controls
            .in_flight
            .submitted
            .store(32 * u64::from(RATE), Ordering::Release);
        assert_eq!(controls.active_track_id().as_deref(), Some("b"));
        assert_eq!(controls.played(), Duration::from_secs(8));

        // Planned early exit does not certify Track A's peak, and each occurrence
        // carries its own Sound Check metadata into its own completed measurement.
        let completed = controls.take_completed_measurements();
        assert_eq!(completed.len(), 2, "{completed:?}");
        let a_measured = completed
            .iter()
            .find(|m| m.track_id == "a")
            .expect("Track A measurement");
        assert!(!a_measured.complete);
        assert!(a_measured.has_sound_check);
        let b_measured = completed
            .iter()
            .find(|m| m.track_id == "b")
            .expect("Track B measurement");
        assert!(b_measured.complete);
        assert!(!b_measured.has_sound_check);
    }

    /// A song whose connection is gone.
    struct Dropped;

    impl crate::PacketSource for Dropped {
        fn next_packet(
            &mut self,
        ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>
        {
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into())
        }
    }

    #[test]
    fn a_song_plays_to_its_end_when_the_next_one_fails_in_the_blend() {
        // AAC-LC in stereo at 44.1 and 48 kHz: the second only follows, at its own rate.
        for asc in [[0x12, 0x10], [0x11, 0x90]] {
            const RATE: u32 = 44_100;
            let a = beat_song(RATE, 330.0);
            let next = Decoder::aac(&asc, Box::new(Dropped)).unwrap();
            let (played, controls) = play_blend(RATE, &a, next);
            assert_eq!(played.len(), a.len());
            assert!(played == a);
            assert_eq!(controls.active_track_id().as_deref(), Some("a"));
            // Its loudness is that of the whole song.
            let measured = controls.take_completed_measurements();
            assert_eq!(measured.len(), 1);
            assert!(measured[0].measured_secs > BLEND_SECS as f32 - 1.0);
        }
    }

    /// A quarter of a second of noise-free tone per count, as a WAV decoder.
    fn tone(rate: u32, quarters: usize) -> Decoder {
        let pcm: Vec<i32> = (0..rate as usize / 4 * quarters)
            .flat_map(|i| {
                let phase = i as f64 / f64::from(rate) * 1_000.0 * std::f64::consts::TAU;
                [(phase.sin() * 5e8) as i32; 2]
            })
            .collect();
        let bytes = crate::mixer::tests::wav_32bit_stereo(rate, &pcm);
        Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
    }

    /// Feeds what fits into the ring: a short song and the one queued behind it.
    fn feed_short(
        decoder: Decoder,
        controls: &Controls,
    ) -> (Fed, Consumer<i32>, Consumer<ScheduledGain>) {
        feed_short_from(decoder, controls, Duration::ZERO)
    }

    fn feed_short_from(
        decoder: Decoder,
        controls: &Controls,
        start: Duration,
    ) -> (Fed, Consumer<i32>, Consumer<ScheduledGain>) {
        let rate = decoder.format().rate;
        let (writer, reader) = RingBuffer::new(BUFFER_SECONDS * rate as usize * 2);
        let (gains, gain_rx) = RingBuffer::new(32);
        let fed = feed(
            decoder,
            writer,
            gains,
            controls,
            Vec::new(),
            true,
            0,
            Some("a".into()),
            0,
            start,
            None,
            None,
            rate,
            2,
            &FeedSync::new(false),
        );
        (fed.unwrap(), reader, gain_rx)
    }

    /// What is heard of the left channel: the output loop and its RT callback, one after the
    /// other. `before` runs ahead of each buffer, with the frames played.
    fn hear(
        controls: &Controls,
        mut reader: Consumer<i32>,
        mut gain_rx: Consumer<ScheduledGain>,
        mut before: impl FnMut(usize),
    ) -> Vec<i32> {
        let rate = controls.rate.load(Ordering::Acquire);
        let (enabled, gain) = controls.effective_loudness();
        let mut normalizer = GainNormalizer::new(rate, enabled, gain);
        normalizer.set_linear(controls.loudness_linear());
        let (mut norm_tx, mut norm_rx) = RingBuffer::new(16);
        let mut pending = PendingGains::default();
        let mut vocal = VocalReducer::new(rate, SingAlongSettings::default());
        let mut seen = controls.loudness_version.load(Ordering::Acquire);
        let mut played = Vec::new();
        while reader.slots() > 0 {
            before(played.len());
            let version = controls.loudness_version.load(Ordering::Acquire);
            if version != seen {
                norm_tx.push(controls.loudness_update_for_rt()).unwrap();
                seen = version;
            }
            update_gains(&mut norm_rx, &mut gain_rx, &mut pending, &mut normalizer);
            let mut dst = [0u8; QUANTUM * 8];
            let n = render_pcm_scheduled(
                &mut reader,
                2,
                played.len() as u64,
                &mut pending,
                &mut normalizer,
                &mut vocal,
                &mut dst,
            );
            played.extend(
                dst[..n * 8]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|f| i32::from_le_bytes([f[0], f[1], f[2], f[3]])),
            );
            let frames = played.len() as u64;
            controls
                .in_flight
                .submitted
                .store(frames, Ordering::Release);
            controls.advance_boundaries(frames);
        }
        played
    }

    #[test]
    fn a_switch_to_another_quality_goes_on_with_the_measurement() {
        let mut low = tone(44_100, 6);
        low.handoff().offer(tone(96_000, 2), Duration::from_secs(1));
        let controls = Controls::new(&Output::default(), low.format(), None, None);
        let Fed::Format {
            decoder,
            carry,
            track_frames,
            track_id,
            track_gen,
            start_offset,
            duration,
            meter,
            ..
        } = feed_short(low, &controls).0
        else {
            panic!("expected another format");
        };
        let (writer, _reader) = RingBuffer::new(BUFFER_SECONDS * 96_000 * 2);
        let (gains, _gains) = RingBuffer::new(32);
        feed(
            decoder,
            writer,
            gains,
            &controls,
            carry,
            false,
            rescale_frames(track_frames, 44_100, 96_000),
            track_id,
            track_gen,
            start_offset,
            duration,
            meter,
            96_000,
            2,
            &FeedSync::new(true),
        )
        .unwrap();
        let measured = controls.take_completed_measurements();
        assert_eq!(measured.len(), 1);
        assert!(
            (1.4..1.6).contains(&measured[0].measured_secs),
            "{measured:?}"
        );
        // A sine of -12.7 dBFS on both channels.
        assert!(
            (measured[0].integrated_lufs + 12.7).abs() < 0.3,
            "{measured:?}"
        );
    }

    /// Half a second of a Dolby Atmos stream in stereo at 48 kHz.
    fn atmos() -> Decoder {
        struct Eac3(std::slice::Chunks<'static, u8>);
        impl crate::PacketSource for Eac3 {
            fn next_packet(
                &mut self,
            ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>
            {
                Ok(self.0.next().map(<[u8]>::to_vec))
            }
        }
        const FRAMES: &[u8] = include_bytes!("../tests/fixtures/eac3-51-48000.eac3");
        Decoder::eac3(
            &[0x0e, 0x00, 0x20, 0x0f, 0x00],
            crate::ChannelLayout::Stereo,
            Box::new(Eac3(FRAMES.chunks(FRAMES.len() / 16))),
        )
        .unwrap()
    }

    #[test]
    fn bit_perfect_playback_keeps_source_pcm_with_processing_requested() {
        let mut reference = tone(44_100, 8);
        let mut expected = Vec::new();
        while let Some(samples) = reference.next_block().unwrap() {
            expected.extend(samples.as_chunks::<2>().0.iter().map(|frame| frame[0]));
        }

        let output = Output {
            bit_perfect: true,
            volume: 0.15,
            loudness_norm: crate::LoudnessSettings {
                enabled: true,
                target_lufs: -10.0,
            },
            sing_along: SingAlongSettings {
                enabled: true,
                vocal_level: 0.0,
            },
            ..Output::default()
        }
        .without_processing();
        let mut source = tone(44_100, 8);
        source.preserve_pcm();
        let controls = Controls::new(&output, source.format(), None, None);
        controls.set_loudness_norm(true, -10.0);
        controls.set_sing_along(SingAlongSettings {
            enabled: true,
            vocal_level: 0.0,
        });
        assert!(output.exclusive);
        assert_eq!(controls.volume(), 1.0);
        assert!(!controls.sing_along().enabled);
        let (fed, reader, gains) = feed_short(source, &controls);
        assert!(matches!(fed, Fed::End));
        assert_eq!(hear(&controls, reader, gains, |_| {}), expected);
    }

    #[test]
    fn a_switch_to_the_stereo_mix_takes_its_level_along() {
        let loudness = |integrated_lufs| crate::Loudness {
            integrated_lufs,
            peak: None,
        };
        // The Atmos mix is turned up by 2 dB. The stereo one has a level of its own, or is
        // measured: a sine of -12.7 LUFS.
        for (known, gain_db) in [(Some(loudness(-8.0)), -8.0), (None, -3.3)] {
            for rate in [48_000, 44_100] {
                let output = Output {
                    loudness_norm: crate::LoudnessSettings {
                        enabled: true,
                        target_lufs: -16.0,
                    },
                    loudness: Some(loudness(-18.0)),
                    ..Output::default()
                };
                let mut song = atmos();
                let stereo = tone(rate, 8).with_loudness(known);
                song.handoff().offer(stereo, Duration::from_millis(320));
                let controls = Controls::new(&output, song.format(), None, None);
                let gain = |want: f32| {
                    let (_, gain) = controls.effective_loudness();
                    assert!(
                        (gain - want).abs() < 0.2,
                        "{gain} dB, not {want}, at {rate} Hz"
                    );
                };
                let (fed, reader, gain_rx) = feed_short(song, &controls);
                let switch = 320 * 48;
                let heard = hear(&controls, reader, gain_rx, |frames| {
                    if frames < switch {
                        gain(2.0);
                    }
                });
                if rate == 48_000 {
                    // Once the gain has glided there, 0.15 s after the frame it is heard from.
                    let settled = &heard[switch + 7_200..];
                    let peak = |part: &[i32]| part.iter().copied().max().unwrap();
                    let want = 5e8 * 10.0_f64.powf(gain_db / 20.0);
                    for part in [&settled[..480], &settled[settled.len() - 480..]] {
                        let off = f64::from(peak(part)) / want;
                        assert!((0.97..1.03).contains(&off), "{known:?}: {off} of the level");
                    }
                } else {
                    let Fed::Format { decoder, meter, .. } = fed else {
                        panic!("expected another format");
                    };
                    assert!(meter.is_none());
                    controls.next_segment(rate, 2);
                    controls.change_mix(
                        decoder.loudness,
                        Mix::Stereo,
                        crate::ChannelLayout::Stereo,
                        None,
                    );
                    if known.is_none() {
                        // Not measured yet.
                        gain(0.0);
                        controls.update_measurement(
                            0,
                            -12.7,
                            0.23,
                            1.0,
                            MeasurementMeta {
                                mix: Mix::Stereo,
                                layout: crate::ChannelLayout::Stereo,
                                has_sound_check: false,
                                rate_matched: false,
                            },
                        );
                    }
                }
                gain(gain_db as f32);
                assert_eq!(controls.transition_seq(), 0);
            }
        }
    }

    #[test]
    fn a_switch_to_the_atmos_mix_starts_its_measurement_anew() {
        let mut stereo = tone(48_000, 8);
        stereo.handoff().offer(atmos(), Duration::from_secs(1));
        let controls = Controls::new(&Output::default(), stereo.format(), None, None);
        assert!(matches!(feed_short(stereo, &controls).0, Fed::End));
        let measured = controls.take_completed_measurements();
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[0].mix, Mix::Atmos);
        assert!(!measured[0].complete);
        assert!(measured[0].measured_secs < 0.6, "{measured:?}");
    }

    #[test]
    fn a_quality_handoff_updates_the_sound_check_flag_without_changing_mix_or_layout() {
        for (first, second) in [(true, false), (false, true)] {
            let mut playing = tone(48_000, 8).with_sound_check(first);
            let next = tone(48_000, 8).with_sound_check(second);
            playing.handoff().offer(next, Duration::from_millis(500));
            let controls = Controls::new(
                &Output::default(),
                playing.format(),
                Some("a".into()),
                Some(Duration::from_secs(2)),
            );
            assert!(matches!(feed_short(playing, &controls).0, Fed::End));
            let measured = controls.take_completed_measurements();
            assert_eq!(measured.len(), 1);
            assert_eq!(measured[0].track_id, "a");
            assert_eq!(measured[0].mix, Mix::Stereo);
            assert_eq!(measured[0].layout, crate::ChannelLayout::Stereo);
            assert_eq!(measured[0].has_sound_check, second);
            assert_eq!(lock(&controls.measured).unwrap().has_sound_check, second);
        }
    }

    #[test]
    fn a_same_mix_handoff_updates_loudness_at_the_audible_boundary() {
        const RATE: u32 = 48_000;
        let loudness = |integrated_lufs| {
            Some(crate::Loudness {
                integrated_lufs,
                peak: None,
            })
        };
        let old = loudness(-18.0);
        let new = loudness(-10.0);
        let mut playing = tone(RATE, 8).with_loudness(old);
        let next = tone(RATE, 4).with_loudness(new);
        playing.handoff().offer(next, Duration::from_millis(500));
        let output = Output {
            loudness_norm: crate::LoudnessSettings {
                enabled: true,
                target_lufs: -16.0,
            },
            loudness: old,
            ..Output::default()
        };
        let controls = Controls::new(
            &output,
            playing.format(),
            Some("a".into()),
            Some(Duration::from_secs(2)),
        );
        let (fed, reader, gain_rx) = feed_short(playing, &controls);
        assert!(matches!(fed, Fed::End));
        let switch = controls.next_boundary_frame.load(Ordering::Acquire);
        assert!(switch > 0, "same-mix handoff did not queue a boundary");
        let before = controls.effective_loudness();
        assert!(before.0);
        assert!((before.1 - 2.0).abs() < 0.01, "{before:?}");
        let mut saw_old = false;
        let mut saw_new = false;
        let played = hear(&controls, reader, gain_rx, |frames| {
            let (enabled, gain) = controls.effective_loudness();
            assert!(enabled);
            if frames < switch as usize {
                assert!((gain - 2.0).abs() < 0.01, "{frames} frames: {gain} dB");
                saw_old = true;
            } else {
                assert!((gain + 6.0).abs() < 0.01, "{frames} frames: {gain} dB");
                saw_new = true;
            }
        });
        assert!(saw_old, "did not hear the old rendition");
        assert!(saw_new, "did not hear the replacement rendition");
        assert!(played.len() > switch as usize + QUANTUM);
        // The same mix and layout keep their meter and completed measurement.
        assert!(
            controls.measurement().is_some(),
            "same-mix handoff discarded the live measurement"
        );
        let measured = controls.take_completed_measurements();
        assert_eq!(measured.len(), 1);
        assert!(measured[0].complete);
        assert!(measured[0].measured_secs > 1.0, "{measured:?}");
        assert_eq!(measured[0].mix, Mix::Stereo);
        assert_eq!(measured[0].layout, crate::ChannelLayout::Stereo);
    }

    #[test]
    fn a_same_mix_handoff_updates_fixed_match_gain_at_the_audible_boundary() {
        const RATE: u32 = 48_000;
        const LEVEL: i32 = 200_000_000;
        let flat = |gain_db: Option<f32>| {
            let pcm = vec![LEVEL; 2 * RATE as usize * 3 / 2];
            let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, &pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false)
                .unwrap()
                .with_loudness_match(gain_db.map(|gain_db| crate::LoudnessMatch { gain_db }))
        };
        let level = |gain_db: Option<f32>| {
            let linear = 10.0_f64.powf(f64::from(gain_db.unwrap_or(0.0)) / 20.0);
            (f64::from(LEVEL) * linear).round() as i32
        };
        for (old_db, new_db) in [
            (Some(3.0), Some(-3.0)),
            (Some(3.0), None),
            (None, Some(3.0)),
        ] {
            let old_match = old_db.map(|gain_db| crate::LoudnessMatch { gain_db });
            let new_match = new_db.map(|gain_db| crate::LoudnessMatch { gain_db });
            let mut playing = flat(old_db);
            playing
                .handoff()
                .offer(flat(new_db), Duration::from_millis(500));
            let output = Output {
                loudness_match: old_match,
                ..Output::default()
            };
            let controls = Controls::new(&output, playing.format(), Some("a".into()), None);
            let (fed, reader, gain_rx) = feed_short(playing, &controls);
            assert!(matches!(fed, Fed::End));
            let switch = controls.next_boundary_frame.load(Ordering::Acquire);
            assert!(switch > 0, "same-mix handoff did not queue a boundary");
            let before = controls.effective_loudness();
            assert_eq!(before.0, old_match.is_some() || new_match.is_some());
            assert!((before.1 - old_db.unwrap_or(0.0)).abs() < 0.01);
            let mut saw_old = false;
            let mut saw_new = false;
            let played = hear(&controls, reader, gain_rx, |frames| {
                let (enabled, gain) = controls.effective_loudness();
                if frames < switch as usize {
                    assert_eq!(enabled, old_match.is_some() || new_match.is_some());
                    assert!(
                        (gain - old_db.unwrap_or(0.0)).abs() < 0.01,
                        "{old_db:?}->{new_db:?} at {frames} frames: {gain} dB"
                    );
                    saw_old = true;
                } else {
                    assert_eq!(enabled, new_match.is_some());
                    assert!(
                        (gain - new_db.unwrap_or(0.0)).abs() < 0.01,
                        "{old_db:?}->{new_db:?} at {frames} frames: {gain} dB"
                    );
                    saw_new = true;
                }
            });
            assert!(saw_old && saw_new);
            assert!(played.len() > switch as usize);
            let index = switch as usize;
            assert!(
                (played[index - 1] - level(old_db)).abs() <= 2,
                "{old_db:?}->{new_db:?}: last old frame {} != {}",
                played[index - 1],
                level(old_db)
            );
            assert!(
                (played[index] - level(new_db)).abs() <= 2,
                "{old_db:?}->{new_db:?}: first new frame {} != {}",
                played[index],
                level(new_db)
            );
        }
    }

    #[test]
    fn a_same_mix_handoff_keeps_bit_perfect_pcm_and_ignores_gain_metadata() {
        const RATE: u32 = 48_000;
        const LEVEL: i32 = 200_000_000;
        let flat = || {
            let pcm = vec![LEVEL; 2 * RATE as usize * 3 / 2];
            let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, &pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
        };
        let mut playing = flat()
            .with_loudness(Some(crate::Loudness {
                integrated_lufs: -18.0,
                peak: None,
            }))
            .with_loudness_match(Some(crate::LoudnessMatch { gain_db: 3.0 }));
        playing.preserve_pcm();
        let next = flat()
            .with_loudness(Some(crate::Loudness {
                integrated_lufs: -10.0,
                peak: None,
            }))
            .with_loudness_match(Some(crate::LoudnessMatch { gain_db: -3.0 }));
        playing.handoff().offer(next, Duration::from_millis(500));
        let output = Output {
            bit_perfect: true,
            loudness_norm: crate::LoudnessSettings {
                enabled: true,
                target_lufs: -10.0,
            },
            ..Output::default()
        }
        .without_processing();
        let controls = Controls::new(&output, playing.format(), Some("a".into()), None);
        assert_eq!(controls.effective_loudness(), (false, 0.0));
        let (fed, reader, gain_rx) = feed_short(playing, &controls);
        assert!(matches!(fed, Fed::End));
        let switch = controls.next_boundary_frame.load(Ordering::Acquire);
        assert!(switch > 0);
        let played = hear(&controls, reader, gain_rx, |_| {
            assert_eq!(controls.effective_loudness(), (false, 0.0));
        });
        assert!(played.len() > switch as usize + QUANTUM);
        assert!(
            played.iter().all(|&sample| sample == LEVEL),
            "bit-perfect PCM was altered by replacement gain metadata"
        );
        assert_eq!(controls.effective_loudness(), (false, 0.0));
        assert!(lock(&controls.loudness_match).is_none());
    }

    #[test]
    fn a_rate_change_same_mix_handoff_updates_loudness_and_keeps_the_measurement() {
        let loudness = |integrated_lufs| {
            Some(crate::Loudness {
                integrated_lufs,
                peak: None,
            })
        };
        let old = loudness(-18.0);
        let new = loudness(-10.0);
        let mut low = tone(44_100, 6).with_loudness(old);
        let next = tone(96_000, 2).with_loudness(new);
        low.handoff().offer(next, Duration::from_secs(1));
        let output = Output {
            loudness_norm: crate::LoudnessSettings {
                enabled: true,
                target_lufs: -16.0,
            },
            loudness: old,
            ..Output::default()
        };
        let controls = Controls::new(&output, low.format(), None, None);
        let Fed::Format {
            decoder,
            carry,
            track_frames,
            track_id,
            track_gen,
            start_offset,
            duration,
            meter,
            metadata_changed,
        } = feed_short(low, &controls).0
        else {
            panic!("expected another format");
        };
        assert!(metadata_changed);
        assert!(meter.is_some(), "same mix/layout should keep the meter");
        let gain = |want: f32| {
            let (_, gain) = controls.effective_loudness();
            assert!((gain - want).abs() < 0.2, "{gain} dB, not {want}");
        };
        gain(2.0);
        controls.next_segment(96_000, 2);
        if metadata_changed {
            controls.change_mix(
                decoder.loudness,
                Mix::Stereo,
                crate::ChannelLayout::Stereo,
                decoder.loudness_match(),
            );
        }
        gain(-6.0);
        assert!(
            controls.measurement().is_some(),
            "rate-changing same-mix handoff discarded the live measurement"
        );
        let (writer, _reader) = RingBuffer::new(BUFFER_SECONDS * 96_000 * 2);
        let (gains, _gains) = RingBuffer::new(32);
        feed(
            decoder,
            writer,
            gains,
            &controls,
            carry,
            false,
            rescale_frames(track_frames, 44_100, 96_000),
            track_id,
            track_gen,
            start_offset,
            duration,
            meter,
            96_000,
            2,
            &FeedSync::new(true),
        )
        .unwrap();
        let measured = controls.take_completed_measurements();
        assert_eq!(measured.len(), 1);
        assert!(measured[0].complete);
        assert!(
            (1.4..1.6).contains(&measured[0].measured_secs),
            "{measured:?}"
        );
    }

    #[test]
    fn sound_check_changes_reach_the_next_song_while_it_is_already_queued() {
        const RATE: u32 = 48_000;
        const LEVEL: i32 = 200_000_000;
        let flat = || {
            let pcm = vec![LEVEL; 2 * RATE as usize * 3 / 2];
            let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, &pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
        };
        let loudness = |integrated_lufs| {
            Some(crate::Loudness {
                integrated_lufs,
                peak: None,
            })
        };
        // Both songs last 1.5 s and join behind each other or over half a second. The change
        // comes while the first one plays, or in either half of the overlap.
        for (mode, change_at) in [
            (lyra_core::TransitionMode::Gapless, 0.5),
            (lyra_core::TransitionMode::crossfade(0.5, false), 0.5),
            (lyra_core::TransitionMode::crossfade(0.5, false), 1.1),
            (lyra_core::TransitionMode::crossfade(0.5, false), 1.35),
        ] {
            for (before, after, gain_b) in [
                ((false, -16.0), (true, -16.0), -2.0),
                ((true, -16.0), (true, -20.0), -6.0),
                ((true, -16.0), (false, -16.0), 0.0),
            ] {
                let output = Output {
                    loudness_norm: crate::LoudnessSettings {
                        enabled: before.0,
                        target_lufs: before.1,
                    },
                    loudness: loudness(-6.0),
                    ..Output::default()
                };
                let a = flat();
                let controls = Controls::new(&output, a.format(), Some("a".into()), None);
                controls.queue_next(QueuedTrack {
                    track_id: "b".into(),
                    decoder: flat(),
                    mode,
                    same_album: false,
                    duration: None,
                    loudness: loudness(-14.0),
                    analyses: None,
                });
                let (_, reader, gain_rx) = feed_short(a, &controls);

                let mut changed = false;
                let played = hear(&controls, reader, gain_rx, |frames| {
                    if !changed && frames as f64 >= change_at * f64::from(RATE) {
                        controls.set_loudness_norm(after.0, after.1);
                        changed = true;
                    }
                });
                let played: Vec<f64> = played
                    .iter()
                    .map(|&left| f64::from(left) / f64::from(LEVEL))
                    .collect();

                let case = format!("{mode:?}, {before:?} to {after:?} at {change_at} s");
                assert_eq!(controls.active_track_id().as_deref(), Some("b"), "{case}");
                let want = 10.0_f64.powf(gain_b / 20.0);
                let end = *played.last().unwrap();
                assert!(
                    (end - want).abs() < 0.01,
                    "{case}: ends at {end}, not {want}"
                );
                let jump = played
                    .array_windows()
                    .map(|[x, y]| (x - y).abs())
                    .fold(0.0, f64::max);
                assert!(jump < 0.002, "{case}: a step of {jump}");
            }
        }
    }

    #[test]
    fn mid_track_rate_switch_preserves_planned_blend_timing() {
        // After 10 s at 96 kHz, switching to 48 kHz must still report 10.0 s (480_000 frames),
        // not 20.0 s (960_000 frames), and vice versa.
        assert_eq!(rescale_frames(960_000, 96_000, 48_000), 480_000);
        assert_eq!(rescale_frames(480_000, 48_000, 96_000), 960_000);
        assert_eq!(rescale_frames(441_000, 44_100, 44_100), 441_000);

        for (from_rate, to_rate) in [(96_000u32, 48_000u32), (48_000u32, 96_000u32)] {
            const SECS: usize = 40;
            const SWITCH_SECS: usize = 10;
            const BEAT: f64 = 0.5;
            let song = |rate: u32, secs: usize, hz: f64| -> Vec<i32> {
                (0..secs * rate as usize)
                    .flat_map(|i| {
                        let t = i as f64 / f64::from(rate);
                        let kick = (-(t % BEAT) * 20.0).exp() * (t % BEAT * 380.0).sin();
                        let x = (t * hz * std::f64::consts::TAU).sin() * 0.2 + kick * 0.5;
                        [(x * 2e9) as i32, (x * 1.9e9) as i32]
                    })
                    .collect()
            };
            let analysis = || {
                let beats: Vec<f64> = (0..SECS * 2).map(|k| k as f64 * BEAT).collect();
                Arc::new(lyra_core::SongAnalysis {
                    mixable: true,
                    duration: SECS as f64,
                    bars: beats.iter().copied().step_by(4).collect(),
                    phrases: beats.iter().copied().step_by(16).collect(),
                    beats,
                    loudness: vec![-10.0; SECS * 2],
                    ..Default::default()
                })
            };
            let wav = |rate: u32, pcm: &[i32]| {
                let bytes = crate::mixer::tests::wav_32bit_stereo(rate, pcm);
                Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false)
                    .unwrap()
            };
            // Simulate resuming Track A at SWITCH_SECS after a Fed::Format switch from `from_rate`
            // to `to_rate`: Track A's remaining 30 s decode at `to_rate`, while `track_frames`
            // came from `from_rate` and is rescaled into `to_rate`.
            let rem_a = song(to_rate, SECS - SWITCH_SECS, 330.0);
            let b = song(to_rate, SECS, 440.0);
            let decoder = wav(to_rate, &rem_a);
            let controls = Controls::new(
                &Output::default(),
                decoder.format(),
                Some("a".into()),
                Some(Duration::from_secs(SECS as u64)),
            );
            controls.queue_next(QueuedTrack {
                track_id: "b".into(),
                decoder: wav(to_rate, &b),
                mode: lyra_core::TransitionMode::AutoMix,
                same_album: false,
                duration: Some(Duration::from_secs(SECS as u64)),
                loudness: None,
                analyses: Some((analysis(), analysis())),
            });
            let initial_frames = rescale_frames(
                SWITCH_SECS as u64 * u64::from(from_rate),
                from_rate,
                to_rate,
            );
            let (writer, mut reader) = RingBuffer::new(BUFFER_SECONDS * to_rate as usize * 2);
            let (gains, _gains) = RingBuffer::new(32);
            let sync = FeedSync::new(false);
            let mut played: Vec<i32> = Vec::new();
            thread::scope(|scope| {
                let feeder = scope.spawn(|| {
                    feed(
                        decoder,
                        writer,
                        gains,
                        &controls,
                        Vec::new(),
                        false,
                        initial_frames,
                        Some("a".into()),
                        0,
                        Duration::ZERO,
                        Some(Duration::from_secs(SECS as u64)),
                        None,
                        to_rate,
                        2,
                        &sync,
                    )
                });
                while !feeder.is_finished() || reader.slots() > 0 {
                    if feeder.is_finished() || reader.slots() > 3 * to_rate as usize * 2 {
                        let chunk = reader.read_chunk(reader.slots()).unwrap();
                        let keep = if feeder.is_finished() {
                            chunk.len()
                        } else {
                            let half = chunk.len() / 2;
                            half - half % 2
                        };
                        let (x, y) = chunk.as_slices();
                        played.extend(x.iter().chain(y).take(keep));
                        chunk.commit(keep);
                        feeder.thread().unpark();
                    } else {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                assert!(matches!(feeder.join().unwrap(), Ok(Fed::End)));
            });

            // Blend is planned for 24.0 s..40.0 s of Track A, which is 14.0 s into the post-switch
            // segment (since SWITCH_SECS = 10 s already played before the rate change).
            let blend_at = (24 - SWITCH_SECS) * to_rate as usize * 2;
            assert!(
                played[..blend_at] == rem_a[..blend_at],
                "blend fired early after {from_rate} -> {to_rate} Hz switch"
            );
            assert!(
                played[blend_at..blend_at + to_rate as usize * 2]
                    != rem_a[blend_at..blend_at + to_rate as usize * 2],
                "blend did not start at planned 24.0 s after {from_rate} -> {to_rate} Hz switch"
            );
        }
    }

    #[test]
    fn bit_perfect_and_exclusive_bypass_rate_matched_transitions() {
        let pcm = |frames: usize| -> Vec<i32> {
            (0..frames)
                .flat_map(|i| {
                    let s = ((i as i64 * 97) % 100_000) as i32 - 50_000;
                    [s, -s]
                })
                .collect()
        };
        let decoder = |rate: u32, pcm: &[i32]| {
            Decoder::media(
                Box::new(std::io::Cursor::new(crate::mixer::tests::wav_32bit_stereo(
                    rate, pcm,
                ))),
                Duration::ZERO,
                false,
            )
            .unwrap()
        };
        for (rate_a, rate_b) in [(44_100u32, 48_000u32), (48_000, 44_100), (44_100, 96_000)] {
            let a_pcm = pcm(rate_a as usize / 2);
            let b_pcm = pcm(rate_b as usize);
            let outputs = [
                Output {
                    bit_perfect: true,
                    ..Output::default()
                }
                .without_processing(),
                Output {
                    exclusive: true,
                    ..Output::default()
                },
            ];
            for output in outputs {
                let controls = Controls::new(
                    &output,
                    decoder(rate_a, &a_pcm).format(),
                    Some("a".into()),
                    None,
                );
                controls.queue_next(QueuedTrack {
                    track_id: "b".into(),
                    decoder: decoder(rate_b, &b_pcm),
                    mode: TransitionMode::crossfade(0.25, false),
                    same_album: false,
                    duration: Some(Duration::from_secs(1)),
                    loudness: None,
                    analyses: None,
                });
                let (fed, reader, gain_rx) = feed_short(decoder(rate_a, &a_pcm), &controls);
                let Fed::NextTrackFormat {
                    mut next,
                    carry,
                    b_offset,
                    ..
                } = fed
                else {
                    panic!("expected a native-format boundary handoff");
                };
                assert!(carry.is_empty());
                assert!(b_offset.is_zero());
                assert_eq!(next.decoder.format().rate, rate_b);
                assert_eq!(next.decoder.format().channels, 2);
                // `hear` returns the left channel only; compare it to Track A's
                // left channel, then verify Track B's untouched interleaved PCM.
                let played = hear(&controls, reader, gain_rx, |_| {});
                let a_left: Vec<i32> = a_pcm.iter().step_by(2).copied().collect();
                assert!(
                    a_pcm
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .all(|frame| frame[0] == -frame[1])
                );
                assert_eq!(played.len(), a_left.len());
                assert_eq!(played, a_left);
                let mut remaining = Vec::new();
                while let Some(block) = next.decoder.next_pcm().unwrap() {
                    remaining.extend_from_slice(block.samples);
                }
                assert_eq!(remaining.len(), b_pcm.len());
                assert_eq!(remaining, b_pcm);
            }
        }
    }

    #[test]
    fn differing_rate_crossfades_stay_on_active_output_for_a_subsequent_track() {
        const RATE_A: u32 = 44_100;
        const RATE_B: u32 = 96_000;
        const RATE_C: u32 = 48_000;
        let song = |rate: u32, frames: usize, hz: f64| -> Vec<i32> {
            (0..frames)
                .flat_map(|i| {
                    let t = i as f64 / f64::from(rate);
                    let x = (std::f64::consts::TAU * hz * t).sin() * 0.3;
                    let s = (x * 2_147_483_648.0) as i32;
                    [s, s]
                })
                .collect()
        };
        let a_pcm = song(RATE_A, RATE_A as usize * 3, 300.0);
        let b_pcm = song(RATE_B, RATE_B as usize * 6, 440.0);
        let c_pcm = song(RATE_C, RATE_C as usize * 2, 550.0);
        let decoder = |rate: u32, pcm: &[i32]| {
            Decoder::media(
                Box::new(std::io::Cursor::new(crate::mixer::tests::wav_32bit_stereo(
                    rate, pcm,
                ))),
                Duration::ZERO,
                false,
            )
            .unwrap()
        };
        let controls = Controls::new(
            &Output::default(),
            decoder(RATE_A, &a_pcm).format(),
            Some("a".into()),
            Some(Duration::from_secs(3)),
        );
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: decoder(RATE_B, &b_pcm),
            mode: TransitionMode::crossfade(1.0, false),
            same_album: false,
            duration: Some(Duration::from_secs(6)),
            loudness: None,
            analyses: None,
        });
        let (writer, mut reader) = RingBuffer::new(BUFFER_SECONDS * RATE_A as usize * 2);
        let (gains, _gain_rx) = RingBuffer::new(32);
        let sync = FeedSync::new(false);
        let mut played: Vec<i32> = Vec::new();
        let mut queued_c = false;
        thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                feed(
                    decoder(RATE_A, &a_pcm),
                    writer,
                    gains,
                    &controls,
                    Vec::new(),
                    true,
                    0,
                    Some("a".into()),
                    0,
                    Duration::ZERO,
                    Some(Duration::from_secs(3)),
                    None,
                    RATE_A,
                    2,
                    &sync,
                )
            });
            while !feeder.is_finished() || reader.slots() > 0 {
                if !queued_c && !controls.has_next.load(Ordering::Acquire) {
                    controls.queue_next(QueuedTrack {
                        track_id: "c".into(),
                        decoder: decoder(RATE_C, &c_pcm),
                        mode: TransitionMode::crossfade(1.0, false),
                        same_album: false,
                        duration: Some(Duration::from_secs(2)),
                        loudness: None,
                        analyses: None,
                    });
                    queued_c = true;
                }
                if feeder.is_finished() || reader.slots() > 3 * RATE_A as usize * 2 {
                    let chunk = reader.read_chunk(reader.slots()).unwrap();
                    let keep = if feeder.is_finished() {
                        chunk.len()
                    } else {
                        let half = chunk.len() / 2;
                        half - half % 2
                    };
                    let (x, y) = chunk.as_slices();
                    played.extend(x.iter().chain(y).take(keep));
                    chunk.commit(keep);
                    feeder.thread().unpark();
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(queued_c, "the second queued track was never installed");
            assert!(matches!(feeder.join().unwrap(), Ok(Fed::End)));
        });
        let expected = RATE_A as usize * 9;
        assert!(
            (played.len() / 2).abs_diff(expected) <= 4,
            "got {} frames, expected about {expected}",
            played.len() / 2
        );
        // Track A's opening is unmodified and the output never reopened at B or C.
        let intro = RATE_A as usize * 2;
        assert_eq!(&played[..intro], &a_pcm[..intro]);
        assert_eq!(controls.rate.load(Ordering::Acquire), RATE_A);
        let frames = (played.len() / 2) as u64;
        controls
            .in_flight
            .submitted
            .store(frames, Ordering::Release);
        controls.advance_boundaries(frames);
        assert_eq!(controls.active_track_id().as_deref(), Some("c"));
        assert_eq!(controls.transition_seq(), 2);
        assert_eq!(lock(&controls.clock).format.rate, RATE_A);
        let completed = controls.take_completed_measurements();
        assert_eq!(completed.len(), 1, "{completed:?}");
        assert_eq!(completed[0].track_id, "a");
        assert!(completed[0].complete);
        let live = lock(&controls.measured).expect("the resampled active track is metered");
        assert!(live.rate_matched());
    }

    fn tiny_wav_decoder(rate: u32) -> Decoder {
        let pcm: Vec<i32> = (0..rate as usize / 4)
            .flat_map(|i| {
                let s = ((i as i64 * 97) % 100_000) as i32 - 50_000;
                [s, -s]
            })
            .collect();
        let bytes = crate::mixer::tests::wav_32bit_stereo(rate, &pcm);
        Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
    }

    #[test]
    fn bit_perfect_still_forces_gapless_and_ignores_mode_changes() {
        let format = crate::Format {
            codec: "alac",
            rate: 44_100,
            channels: 2,
        };
        let output = Output {
            bit_perfect: true,
            ..Output::default()
        }
        .without_processing();
        let controls = Controls::new(&output, format, None, None);
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: tiny_wav_decoder(96_000),
            mode: TransitionMode::crossfade(1.0, false),
            same_album: false,
            duration: None,
            loudness: None,
            analyses: None,
        });
        assert_eq!(
            lock(&controls.next_track).as_ref().unwrap().track.mode,
            TransitionMode::Gapless
        );
        controls.set_transition_mode(TransitionMode::AutoMix);
        assert_eq!(
            lock(&controls.next_track).as_ref().unwrap().track.mode,
            TransitionMode::Gapless
        );
    }

    #[test]
    fn exclusive_same_rate_crossfade_and_mode_changes_still_work() {
        let format = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let output = Output {
            exclusive: true,
            ..Output::default()
        };
        let controls = Controls::new(&output, format, Some("a".into()), None);
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: tiny_wav_decoder(48_000),
            mode: TransitionMode::AutoMix,
            same_album: false,
            duration: None,
            loudness: None,
            analyses: None,
        });
        assert_eq!(
            lock(&controls.next_track).as_ref().unwrap().track.mode,
            TransitionMode::AutoMix
        );
        controls.set_transition_mode(TransitionMode::crossfade(1.0, false));
        assert_eq!(
            lock(&controls.next_track).as_ref().unwrap().track.mode,
            TransitionMode::crossfade(1.0, false)
        );

        let song = |frames: usize, hz: f64| -> Vec<i32> {
            (0..frames)
                .flat_map(|i| {
                    let t = i as f64 / 48_000.0;
                    let sample =
                        ((std::f64::consts::TAU * hz * t).sin() * 0.25 * 2_147_483_648.0) as i32;
                    [sample, sample]
                })
                .collect()
        };
        let a_pcm = song(48_000 * 2, 300.0);
        let bytes_a = crate::mixer::tests::wav_32bit_stereo(48_000, &a_pcm);
        let a = Decoder::media(
            Box::new(std::io::Cursor::new(bytes_a)),
            Duration::ZERO,
            false,
        )
        .unwrap();
        let bytes_b = crate::mixer::tests::wav_32bit_stereo(48_000, &song(48_000 * 2, 440.0));
        let b = Decoder::media(
            Box::new(std::io::Cursor::new(bytes_b)),
            Duration::ZERO,
            false,
        )
        .unwrap();
        let controls = Controls::new(&output, a.format(), Some("a".into()), None);
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: b,
            mode: TransitionMode::crossfade(1.0, false),
            same_album: false,
            duration: Some(Duration::from_secs(2)),
            loudness: None,
            analyses: None,
        });
        let (fed, reader, gain_rx) = feed_short(a, &controls);
        assert!(matches!(fed, Fed::End));
        let played = hear(&controls, reader, gain_rx, |_| {});
        let expected_frames = 48_000usize * 3;
        assert!(
            played.len().abs_diff(expected_frames) <= 2,
            "exclusive same-rate crossfade did not overlap: {} frames, expected {expected_frames}",
            played.len()
        );
        let prefix = 48_000;
        let a_left: Vec<i32> = a_pcm.iter().step_by(2).copied().collect();
        assert_eq!(&played[..prefix], &a_left[..prefix]);
    }

    #[test]
    fn committed_join_uses_the_taken_tracks_mode_not_a_stale_peek() {
        let format = crate::Format {
            codec: "alac",
            rate: 44_100,
            channels: 2,
        };
        let controls = Controls::new(&Output::default(), format, None, None);
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: tiny_wav_decoder(96_000),
            mode: TransitionMode::crossfade(1.0, false),
            same_album: false,
            duration: None,
            loudness: None,
            analyses: None,
        });
        let peeked = controls.peek_join(44_100, 2, 0.0).unwrap();
        assert_ne!(peeked, Join::Gapless);
        controls.set_transition_mode(TransitionMode::Gapless);
        let (track, committed) = controls.take_next_joined(44_100, 2, 0.0).unwrap();
        assert_eq!(track.mode, TransitionMode::Gapless);
        assert_eq!(committed, Join::Gapless);
        assert_eq!(track.decoder.format().rate, 96_000);

        let controls = Controls::new(&Output::default(), format, Some("a".into()), None);
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: tiny_wav_decoder(96_000),
            mode: TransitionMode::crossfade(1.0, false),
            same_album: false,
            duration: None,
            loudness: None,
            analyses: None,
        });
        controls.set_transition_mode(TransitionMode::Gapless);
        let a = tiny_wav_decoder(44_100);
        let (fed, _reader, _gain_rx) = feed_short(a, &controls);
        let Fed::NextTrackFormat { next, .. } = fed else {
            panic!("gapless committed join must not resample the incoming track");
        };
        assert_eq!(next.decoder.format().rate, 96_000);
    }

    #[test]
    fn outputting_silence_during_starvation_keeps_the_device_alive() {
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let controls = Controls::new(&Output::default(), fmt, Some("track-a".into()), None);
        let render = RenderState::new(FeedSync::new(false), &controls);
        let mut underruns = 0;
        assert!(!render.report_progress(&controls, &mut underruns, 48_000));
        for n in 1..=3 {
            render.underruns.store(n, Ordering::Relaxed);
            assert!(render.report_progress(&controls, &mut underruns, 48_000));
            assert_eq!(controls.in_flight.submitted.load(Ordering::Relaxed), 0);
        }
        assert!(!render.report_progress(&controls, &mut underruns, 48_000));
    }

    /// Controls for one second of sound, handed over evenly to a device that plays it 300 ms
    /// later, at the moment when the last of it was handed over.
    fn one_second_on_bluetooth() -> Controls {
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let controls = Controls::new(&Output::default(), fmt, None, None);
        controls.in_flight.add_silence();
        hand_over(&controls, 1000);
        controls
    }

    fn hand_over(controls: &Controls, ms: u64) {
        let delay = Duration::from_millis(300);
        controls
            .in_flight
            .add(ms * 48, Duration::from_millis(ms), delay);
    }

    fn pass(controls: &mut Controls, ms: u64) {
        Arc::get_mut(&mut controls.in_flight).unwrap().start -= Duration::from_millis(ms);
    }

    /// The test itself takes a moment, during which the position goes on.
    #[track_caller]
    fn assert_heard(controls: &Controls, ms: u128) {
        let heard = controls.played().as_millis();
        assert!((ms..ms + 40).contains(&heard), "{heard} ms, not {ms}");
    }

    #[test]
    fn position_leaves_out_what_the_device_still_has_to_play() {
        let mut controls = one_second_on_bluetooth();
        assert_heard(&controls, 700);
        // The end is still heard after a pause.
        controls.in_flight.add_silence();
        pass(&mut controls, 200);
        assert_heard(&controls, 900);
        pass(&mut controls, 800);
        assert_heard(&controls, 1000);
        // It stays there until the sound is back.
        hand_over(&controls, 20);
        assert_heard(&controls, 1000);
        pass(&mut controls, 200);
        hand_over(&controls, 200);
        assert_heard(&controls, 1000);
        pass(&mut controls, 200);
        hand_over(&controls, 200);
        assert_heard(&controls, 1120);
    }

    /// Queues song "b" right behind what was handed over.
    fn push_song(controls: &Controls, loudness: Option<crate::Loudness>) {
        controls.push_boundary(TrackBoundary {
            at_frame: controls.in_flight.submitted.load(Ordering::Acquire),
            b_offset: Duration::ZERO,
            track_id: "b".into(),
            format: crate::Format {
                codec: "alac",
                rate: 48_000,
                channels: 2,
            },
            duration: None,
            loudness,
            loudness_match: None,
        });
    }

    #[test]
    fn the_last_song_is_active_once_the_output_ends() {
        let controls = one_second_on_bluetooth();
        push_song(&controls, None);
        // Shorter than what is on its way.
        hand_over(&controls, 100);
        assert_eq!(controls.active_track_id(), None);
        controls.finish(&Ok(()));
        assert_eq!(controls.transition_seq(), 1);
        assert_eq!(controls.active_track_id().as_deref(), Some("b"));
    }

    #[test]
    fn sound_check_leaves_an_unknown_mix_to_the_meter_even_with_a_fixed_match() {
        let controls = one_second_on_bluetooth();
        controls.set_loudness_norm(true, -16.0);
        controls.push_mix_change(
            u64::MAX - 1,
            None,
            Mix::Atmos,
            crate::ChannelLayout::Stereo,
            Some(crate::LoudnessMatch { gain_db: 3.0 }),
        );
        assert_eq!(controls.loudness_update_for_rt(), (true, 0.0, None, false));
        controls.set_loudness_norm(false, -16.0);
        assert_eq!(
            controls.loudness_update_for_rt(),
            (true, 0.0, Some(3.0), true)
        );
    }

    #[test]
    fn only_a_full_uninterrupted_decode_certifies_the_peak() {
        for start in [Duration::ZERO, Duration::from_millis(250)] {
            let song = tone(48_000, 4);
            let output = Output {
                start_offset: start,
                ..Output::default()
            };
            let controls = Controls::new(&output, song.format(), Some("a".into()), None);
            let (fed, _, _) = feed_short_from(song, &controls, start);
            assert!(matches!(fed, Fed::End));
            let measured = controls.take_completed_measurements();
            assert_eq!(measured.len(), 1);
            assert_eq!(measured[0].complete, start.is_zero());
        }
    }

    #[test]
    fn sound_check_fits_the_song_being_rendered() {
        let controls = one_second_on_bluetooth();
        let loudness = |integrated_lufs| {
            Some(crate::Loudness {
                integrated_lufs,
                peak: None,
            })
        };
        *lock(&controls.loudness) = loudness(-10.0);
        push_song(&controls, loudness(-20.0));
        // The old song is still heard, and the new one is being rendered.
        hand_over(&controls, 100);
        controls.set_loudness_norm(true, -16.0);
        assert_eq!(controls.active_track_id(), None);
        assert_eq!(
            controls.loudness_update_for_rt(),
            (true, controls.gain_for(loudness(-20.0), None), None, false)
        );
        assert_ne!(
            controls.gain_for(loudness(-20.0), None),
            controls.effective_loudness().1
        );
    }

    #[test]
    fn the_next_song_takes_over_when_it_is_heard() {
        let mut controls = one_second_on_bluetooth();
        push_song(&controls, None);
        // The next song is on its way, and the end of this one is still heard.
        pass(&mut controls, 100);
        hand_over(&controls, 100);
        assert_heard(&controls, 800);
        assert_eq!(controls.active_track_id(), None);
        assert_eq!(controls.transition_seq(), 0);

        pass(&mut controls, 250);
        assert_eq!(controls.active_track_id().as_deref(), Some("b"));
        assert_eq!(controls.transition_seq(), 1);
        assert_heard(&controls, 50);
    }

    #[test]
    fn dropouts_in_a_row_do_not_move_the_position_back() {
        let mut controls = one_second_on_bluetooth();
        controls.in_flight.add_silence();
        pass(&mut controls, 100);
        assert_heard(&controls, 800);
        pass(&mut controls, 50);
        hand_over(&controls, 50);
        assert_heard(&controls, 850);
        controls.in_flight.add_silence();
        assert_heard(&controls, 850);
        controls.in_flight.add_silence();
        assert_heard(&controls, 850);
        pass(&mut controls, 100);
        hand_over(&controls, 50);
        assert_heard(&controls, 950);
        pass(&mut controls, 300);
        assert_heard(&controls, 1100);
    }

    #[test]
    fn a_quality_change_keeps_the_sound_that_is_still_on_its_way() {
        let mut controls = one_second_on_bluetooth();
        controls.next_segment(96_000, 2);
        assert_heard(&controls, 700);
        pass(&mut controls, 100);
        assert_heard(&controls, 800);
        drop(RenderState::new(FeedSync::new(false), &controls));
        assert_heard(&controls, 800);
        pass(&mut controls, 300);
        assert_heard(&controls, 1000);
    }

    #[test]
    fn sound_in_flight_is_never_read_half_written() {
        let in_flight = crate::InFlight::default();
        let state = |n: u64| {
            let time = Duration::from_nanos(n);
            crate::Pending {
                lands_at: time,
                silent_from: time,
                since_silence: time,
            }
        };
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=1_000_000 {
                    in_flight.write(1, state(n));
                }
                done.store(true, Ordering::Release);
            });
            while !done.load(Ordering::Acquire) {
                let (submitted, pending) = in_flight.read();
                assert_eq!(pending, state(submitted));
            }
        });
    }

    #[test]
    fn position_only_goes_forward_while_the_quality_changes() {
        let controls = one_second_on_bluetooth();
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=20_000 {
                    // 10 ms at each rate, heard at once.
                    let rate = if n % 2 == 0 { 48_000 } else { 96_000 };
                    controls.next_segment(rate, 2);
                    controls.in_flight.add(
                        u64::from(rate) / 100,
                        Duration::from_millis(10),
                        Duration::ZERO,
                    );
                }
                done.store(true, Ordering::Release);
            });
            let mut last = Duration::ZERO;
            while !done.load(Ordering::Acquire) {
                let now = controls.played();
                assert!(now >= last, "{now:?} after {last:?}");
                last = now;
            }
        });
        assert_eq!(controls.played(), Duration::from_secs(201));
    }

    #[test]
    fn crossing_track_boundary_flips_active_track_and_resets_position_atomically() {
        let fmt_a = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let fmt_b = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let notified = Arc::new(AtomicU64::new(0));
        let notified_clone = notified.clone();
        let controls = Controls {
            notify: Box::new(move || {
                notified_clone.fetch_add(1, Ordering::AcqRel);
            }),
            ..Controls::new(
                &Output::default(),
                fmt_a,
                Some("track-a".into()),
                Some(Duration::from_secs(10)),
            )
        };
        controls.push_boundary(TrackBoundary {
            at_frame: 48_000,
            b_offset: Duration::ZERO,
            track_id: "track-b".into(),
            format: fmt_b,
            duration: Some(Duration::from_secs(20)),
            loudness: Some(crate::Loudness {
                integrated_lufs: -11.5,
                peak: None,
            }),
            loudness_match: None,
        });

        let render = RenderState::new(FeedSync::new(false), &controls);
        let mut underruns = 0;

        // Half a second into Track A: still Track A.
        render.in_flight.submitted.store(24_000, Ordering::Release);
        render.report_progress(&controls, &mut underruns, 48_000);
        assert_eq!(controls.active_track_id().as_deref(), Some("track-a"));
        assert_eq!(controls.played(), Duration::from_millis(500));
        assert_eq!(controls.transition_seq(), 0);
        assert_eq!(notified.load(Ordering::Acquire), 0);

        // Cross exact boundary at frame 48_000 + 24_000 frames into Track B:
        // active track flips to B, position resets relative to B's start, loudness gain updates, notify fires once!
        controls.set_loudness_norm(true, -16.0);
        render.in_flight.submitted.store(72_000, Ordering::Release);
        render.report_progress(&controls, &mut underruns, 48_000);
        assert_eq!(controls.active_track_id().as_deref(), Some("track-b"));
        assert_eq!(controls.active_duration(), Some(Duration::from_secs(20)));
        assert_eq!(controls.played(), Duration::from_millis(500));
        assert_eq!(controls.transition_seq(), 1);
        assert_eq!(notified.load(Ordering::Acquire), 1);
        assert_eq!(controls.effective_loudness(), (true, -4.5));
    }

    #[test]
    fn next_track_loudness_does_not_leak_into_current_track_before_boundary() {
        let fmt = crate::Format {
            codec: "alac",
            rate: 48_000,
            channels: 2,
        };
        let out = Output {
            loudness_norm: crate::LoudnessSettings {
                enabled: true,
                target_lufs: -16.0,
            },
            ..Output::default()
        };
        let controls = Controls::new(
            &out,
            fmt,
            Some("track-a".into()),
            Some(Duration::from_secs(60)),
        );
        // Track A (gen 0) is measured at -10 LUFS (peak 0.9) -> adaptive gain -6 dB.
        controls.update_measurement(
            0,
            -10.0,
            0.9,
            10.0,
            MeasurementMeta {
                mix: Mix::Stereo,
                layout: crate::ChannelLayout::Stereo,
                has_sound_check: false,
                rate_matched: false,
            },
        );
        let (_, gain_a) = controls.effective_loudness();
        assert!((gain_a - (-6.0)).abs() < 0.05, "gain_a={gain_a}");

        // Decode thread queues Track B (gen 1) at frame 48_000 while PipeWire is still at frame 12_000.
        controls.push_boundary(TrackBoundary {
            at_frame: 48_000,
            b_offset: Duration::ZERO,
            track_id: "track-b".into(),
            format: fmt,
            duration: Some(Duration::from_secs(60)),
            loudness: None,
            loudness_match: None,
        });
        let ver_before = controls.loudness_version.load(Ordering::Acquire);

        // Track B (gen 1) decodes ahead and measures -20 LUFS (very quiet, wants +4 dB):
        // this MUST stay staged and MUST NOT affect Track A's audible gain or active measurement!
        controls.update_measurement(
            1,
            -20.0,
            0.2,
            5.0,
            MeasurementMeta {
                mix: Mix::Stereo,
                layout: crate::ChannelLayout::Stereo,
                has_sound_check: false,
                rate_matched: false,
            },
        );
        assert_eq!(
            controls.loudness_version.load(Ordering::Acquire),
            ver_before
        );
        let (_, still_gain_a) = controls.effective_loudness();
        assert!(
            (still_gain_a - (-6.0)).abs() < 0.05,
            "Track B leaked into Track A gain: {still_gain_a}"
        );
        assert!((lock(&controls.measured).unwrap().integrated_lufs - (-10.0)).abs() < 0.01);

        // Once PipeWire crosses frame 48_000, Track B's staged measurement takes effect!
        controls
            .in_flight
            .submitted
            .store(48_000, Ordering::Release);
        assert_eq!(controls.transition_seq(), 1);
        assert_eq!(controls.active_track_id().as_deref(), Some("track-b"));
        let (_, gain_b) = controls.effective_loudness();
        assert!(
            (gain_b - 4.0).abs() < 0.05,
            "Track B staged gain should activate at boundary: gain_b={gain_b}"
        );
        assert!((lock(&controls.measured).unwrap().integrated_lufs - (-20.0)).abs() < 0.01);
    }

    #[test]
    fn render_pcm_scheduled_applies_gain_at_exact_boundary_frame() {
        const CH: usize = 2;
        const STRIDE: usize = CH * size_of::<i32>();
        let (mut writer, mut reader) = RingBuffer::new(16 * CH);
        // 8 constant stereo frames at amplitude 100_000.
        let input = [100_000i32; 8 * CH];
        writer.push_entire_slice(&input).unwrap();

        // Start at 0 dB; schedule an exact -6.0206 dB (0.5x) snap at frame 4!
        let mut norm = GainNormalizer::new(48_000, true, 0.0);
        let mut vr = VocalReducer::new(48_000, SingAlongSettings::default());
        let mut pending = PendingGains::default();
        pending.push(ScheduledGain {
            at_frame: 4,
            mix_db: -6.020_6,
            song_db: None,
        });
        let mut dst = [0u8; 8 * STRIDE];
        let written = render_pcm_scheduled(
            &mut reader,
            CH,
            0,
            &mut pending,
            &mut norm,
            &mut vr,
            &mut dst,
        );
        assert_eq!(written, 8);
        let samples: Vec<i32> = dst
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| i32::from_le_bytes(b))
            .collect();
        // Frames 0..4 stay at 100_000 (0 dB); frames 4..8 snap immediately to ~50_000 (-6.02 dB).
        for f in 0..4 {
            assert_eq!(samples[f * 2], 100_000, "pre-boundary frame {f}");
        }
        for f in 4..8 {
            assert!(
                (samples[f * 2] - 50_000).abs() <= 2,
                "post-boundary frame {f} = {}",
                samples[f * 2]
            );
        }
    }

    const QUANTUM: usize = 1024;

    /// Plays `source` in callbacks of [`QUANTUM`] frames, as the RT callback does. `before` runs
    /// ahead of each one.
    fn play_through(
        source: &[i32],
        channels: usize,
        pending: &mut PendingGains,
        normalizer: &mut GainNormalizer,
        vocal: &mut VocalReducer,
        eq: &mut EqFilter,
        mut before: impl FnMut(usize, &mut EqFilter, &mut VocalReducer),
    ) -> Vec<i32> {
        let (mut writer, mut reader) = RingBuffer::new(source.len());
        writer.push_entire_slice(source).unwrap();
        let stride = channels * size_of::<i32>();
        let mut played: Vec<i32> = Vec::new();
        let mut frames = 0;
        for callback in 0.. {
            before(callback, eq, vocal);
            let finished = reader.slots() / channels < vocal.frames_needed(QUANTUM, channels);
            let mut dst = vec![0; QUANTUM * stride];
            let n = render_frames(
                &mut reader,
                channels,
                frames,
                finished,
                pending,
                normalizer,
                vocal,
                eq,
                &mut dst,
            );
            assert!(
                finished || n == QUANTUM,
                "callback {callback} came up short"
            );
            frames += n as u64;
            let samples = dst[..n * stride].as_chunks::<4>().0;
            played.extend(samples.iter().map(|&b| i32::from_le_bytes(b)));
            if reader.is_empty() && vocal.held_frames() == 0 {
                break;
            }
        }
        played
    }

    #[test]
    fn with_every_effect_off_the_output_is_the_source_bit_for_bit() {
        // Vocals turned down, but Sing-Along itself is off.
        let off = SingAlongSettings {
            enabled: false,
            vocal_level: 0.0,
        };
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            for channels in [2usize, 6, 8] {
                let mut x = 0x9E37_79B9_7F4A_7C15_u64;
                let mut source: Vec<i32> = (0..rate as usize / 4 * channels)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x as i32
                    })
                    .collect();
                source[..4].copy_from_slice(&[i32::MIN, i32::MAX, -1, 1]);
                let played = play_through(
                    &source,
                    channels,
                    &mut PendingGains::default(),
                    &mut GainNormalizer::new(rate, false, -6.0),
                    &mut VocalReducer::new(rate, off),
                    &mut EqFilter::new(rate),
                    |_, _, vocal| vocal.set(off),
                );
                assert!(played == source, "{channels} channels at {rate} Hz");
            }
        }
    }

    #[test]
    fn switching_the_equalizer_live_neither_skips_nor_repeats_frames() {
        let loud = Equalizer {
            preamp_db: 0.0,
            auto_preamp: false,
            bands_db: [7.0; 10],

            parametric: Default::default(),
        };
        for channels in [2usize, 6, 8] {
            let source: Vec<i32> = (0..48_000 * channels as i64)
                .map(|i| ((i * 7_919_993) % (1 << 32) - (1 << 31)) as i32)
                .collect();
            let mut eq = EqFilter::new(48_000);
            let played = play_through(
                &source,
                channels,
                &mut PendingGains::default(),
                &mut GainNormalizer::new(48_000, false, 0.0),
                &mut VocalReducer::new(48_000, SingAlongSettings::default()),
                &mut eq,
                |callback, eq, _| match callback {
                    4 => eq.set(Some(&loud)),
                    10 => eq.set(None),
                    _ => {}
                },
            );
            assert_eq!(played.len(), source.len());
            let differ = |&i: &usize| played[i] != source[i];
            let first = (0..source.len()).find(differ).unwrap() / channels;
            let last = (0..source.len()).rfind(differ).unwrap() / channels;
            assert!(first >= 4 * QUANTUM, "changed before it was on: {first}");
            assert!(
                (10 * QUANTUM..30 * QUANTUM).contains(&last),
                "exact again from frame {last}"
            );
            assert!(eq.is_bypassed());
        }
    }

    #[test]
    fn scheduled_gain_lands_on_its_frame_while_the_equalizer_is_active() {
        let source = [100_000i32; 4096 * 2];
        let mut pending = PendingGains::default();
        pending.push(ScheduledGain {
            at_frame: 1500,
            mix_db: -6.020_6,
            song_db: None,
        });
        let quieter = Equalizer {
            preamp_db: -6.020_6,
            ..Equalizer::default()
        };
        let played = play_through(
            &source,
            2,
            &mut pending,
            &mut GainNormalizer::new(48_000, true, 0.0),
            &mut VocalReducer::new(48_000, SingAlongSettings::default()),
            &mut EqFilter::with_settings(48_000, Some(&quieter)),
            |_, _, _| {},
        );
        assert_eq!(played.len(), source.len());
        for (frame, samples) in played.as_chunks::<2>().0.iter().enumerate() {
            let want = if frame < 1500 { 50_000 } else { 25_000 };
            assert!(
                samples.iter().all(|s| (s - want).abs() <= 2),
                "frame {frame}: {samples:?}"
            );
        }
    }

    #[test]
    fn sound_check_and_sing_along_feed_the_equalizer_without_clipping() {
        let dance = Equalizer {
            preamp_db: 0.0,
            auto_preamp: true,
            bands_db: lyra_core::EqualizerPreset::Dance.bands(),

            parametric: Default::default(),
        };
        // A 60 Hz stereo tone wider than mono so Sing-Along stays on.
        // At +12 dB Sound Check boost, a track has headroom (compute_gain_db caps boost to
        // keep peaks under -1 dBFS); driving a 0 dBFS sine +12 dB turns it into a square wave.
        for (gain_db, amplitude, min_peak) in
            [(-9.0, 0.999, 0.3), (0.0, 0.999, 0.7), (12.0, 0.22, 0.7)]
        {
            let source: Vec<i32> = (0..48_000)
                .flat_map(|i| {
                    let phase = 2.0 * std::f64::consts::PI * 60.0 * f64::from(i) / 48_000.0;
                    [phase.sin(), phase.cos()].map(|x| (x * amplitude * f64::from(i32::MAX)) as i32)
                })
                .collect();
            let sing_along = SingAlongSettings {
                enabled: true,
                vocal_level: 0.2,
            };
            let played = play_through(
                &source,
                2,
                &mut PendingGains::default(),
                &mut GainNormalizer::new(48_000, true, gain_db),
                &mut VocalReducer::new(48_000, sing_along),
                &mut EqFilter::with_settings(48_000, Some(&dance)),
                |_, _, _| {},
            );
            assert_eq!(played.len(), source.len());
            let clipped = played[played.len() / 2..]
                .iter()
                .filter(|&&s| s == i32::MAX || s == i32::MIN)
                .count();
            assert_eq!(clipped, 0, "{gain_db} dB clipped {clipped} samples");
            let peak = played.iter().map(|s| s.unsigned_abs()).max().unwrap();
            let peak = f64::from(peak) / 2_147_483_648.0;
            assert!(peak <= 1.0, "{peak}");
            assert!(peak > min_peak, "{gain_db} dB: only {peak}");
        }
    }
    #[test]
    fn live_sing_along_preserves_every_frame_and_drains_back_to_dry() {
        let settings = SingAlongSettings {
            enabled: true,
            vocal_level: 0.,
        };
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let mut vr = VocalReducer::new(rate, SingAlongSettings::default());
            let source: Vec<_> = (0..rate as i32 / 2 + 37)
                .flat_map(|i| {
                    let m = (200_000_000.
                        * (f64::from(i) * std::f64::consts::TAU * 500. / f64::from(rate)).cos())
                        as i32;
                    let s = 40_000_000 + i;
                    [m + s, m - s]
                })
                .collect();
            let played = play_through(
                &source,
                2,
                &mut PendingGains::default(),
                &mut GainNormalizer::new(rate, false, 0.),
                &mut vr,
                &mut EqFilter::new(rate),
                |callback, _, v| match callback {
                    1 | 7 => v.set(settings),
                    5 | 9 => v.set(SingAlongSettings::default()),
                    3 => v.set(SingAlongSettings {
                        vocal_level: 0.45,
                        ..settings
                    }),
                    _ => {}
                },
            );
            assert_eq!(played.len(), source.len());
            assert_eq!(played[..2 * QUANTUM], source[..2 * QUANTUM]);
            assert_ne!(
                played[6 * QUANTUM..8 * QUANTUM],
                source[6 * QUANTUM..8 * QUANTUM]
            );
            assert_eq!(played[played.len() - 200..], source[source.len() - 200..]);
            assert!(!vr.buffering());
            for (i, &[l, r]) in played.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(l - r, 2 * (40_000_000 + i as i32), "{rate} Hz frame {i}");
                if i > 0 {
                    assert!(
                        (l - played[2 * i - 2]).abs() < 20_000_000,
                        "jump at {rate} Hz frame {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn mixed_rate_planned_blend_keeps_beat_timing_and_remainder() {
        const RATE_A: u32 = 44_100;
        const RATE_B: u32 = 48_000;
        let a = beat_song(RATE_A, 330.0);
        let b_native = beat_song(RATE_B, 440.0);
        let analysis = || {
            let beats: Vec<f64> = (0..BLEND_SECS * 2).map(|k| k as f64 * 0.5).collect();
            Arc::new(lyra_core::SongAnalysis {
                mixable: true,
                duration: BLEND_SECS as f64,
                bars: beats.iter().copied().step_by(4).collect(),
                phrases: beats.iter().copied().step_by(16).collect(),
                beats,
                loudness: vec![-10.0; BLEND_SECS * 2],
                ..Default::default()
            })
        };
        let wav_decoder = |rate: u32, pcm: &[i32]| {
            let bytes = crate::mixer::tests::wav_32bit_stereo(rate, pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
        };
        let mut expected_b = wav_decoder(RATE_B, &b_native);
        expected_b.matched_rate(RATE_A).unwrap();
        let mut resampled_b = Vec::new();
        while let Some(block) = expected_b.next_pcm().unwrap() {
            resampled_b.extend_from_slice(block.samples);
        }

        let duration = Some(Duration::from_secs(BLEND_SECS as u64));
        let decoder = wav_decoder(RATE_A, &a).with_sound_check(true);
        let controls = Controls::new(
            &Output::default(),
            decoder.format(),
            Some("a".into()),
            duration,
        );
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: wav_decoder(RATE_B, &b_native).with_sound_check(false),
            mode: TransitionMode::AutoMix,
            same_album: false,
            duration,
            loudness: None,
            analyses: Some((analysis(), analysis())),
        });
        let (writer, mut reader) = RingBuffer::new(BUFFER_SECONDS * RATE_A as usize * 2);
        let (gains, _gains) = RingBuffer::new(32);
        let sync = FeedSync::new(false);
        let mut played: Vec<i32> = Vec::new();
        thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                feed(
                    decoder,
                    writer,
                    gains,
                    &controls,
                    Vec::new(),
                    true,
                    0,
                    Some("a".into()),
                    0,
                    Duration::ZERO,
                    duration,
                    None,
                    RATE_A,
                    2,
                    &sync,
                )
            });
            while !feeder.is_finished() || reader.slots() > 0 {
                if feeder.is_finished() || reader.slots() > 3 * RATE_A as usize * 2 {
                    let chunk = reader.read_chunk(reader.slots()).unwrap();
                    let keep = if feeder.is_finished() {
                        chunk.len()
                    } else {
                        let half = chunk.len() / 2;
                        half - half % 2
                    };
                    let (x, y) = chunk.as_slices();
                    played.extend(x.iter().chain(y).take(keep));
                    chunk.commit(keep);
                    feeder.thread().unpark();
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(matches!(feeder.join().unwrap(), Ok(Fed::End)));
        });

        let rate = RATE_A as usize;
        let start = 24 * rate * 2;
        let end = 40 * rate * 2;
        assert_eq!(controls.rate.load(Ordering::Acquire), RATE_A);
        assert!(played[..start] == a[..start], "before the blend");
        let b_from = 16 * rate * 2;
        assert_eq!(played.len(), end + resampled_b.len() - b_from);
        assert_eq!(
            played[end..],
            resampled_b[b_from..],
            "remainder of resampled B"
        );
        assert!(played[start..end] != a[start..end]);
        controls
            .in_flight
            .submitted
            .store(32 * u64::from(RATE_A), Ordering::Release);
        assert_eq!(controls.active_track_id().as_deref(), Some("b"));
        assert_eq!(controls.clock.lock().unwrap().format.rate, RATE_A);
        assert_eq!(controls.played(), Duration::from_secs(8));
        // The planned early exit leaves Track A incomplete and keeps its own
        // per-occurrence Sound Check metadata; resampled Track B stays out of
        // the native completed-measurement cache and keeps its own metadata.
        let completed = controls.take_completed_measurements();
        assert_eq!(completed.len(), 1, "{completed:?}");
        assert_eq!(completed[0].track_id, "a");
        assert!(!completed[0].complete);
        assert!(completed[0].has_sound_check);
        assert_eq!(completed[0].mix, Mix::Stereo);
        assert_eq!(completed[0].layout, crate::ChannelLayout::Stereo);
        let live = lock(&controls.measured).expect("resampled Track B is metered");
        assert!(live.rate_matched());
        assert!(!live.has_sound_check);
        assert_eq!(live.mix, Mix::Stereo);
        assert_eq!(live.layout, crate::ChannelLayout::Stereo);
    }

    #[test]
    fn planned_exclusive_mixed_rate_automix_is_full_length_without_skip_or_fade() {
        const RATE_A: u32 = 44_100;
        const RATE_B: u32 = 96_000;
        const FRAMES_A: usize = RATE_A as usize * 6;
        const FRAMES_B: usize = RATE_B as usize * 6;
        let pcm = |frames: usize, seed: i64| -> Vec<i32> {
            (0..frames)
                .flat_map(|i| {
                    let s = ((i as i64 * 97 + seed) % 200_001 - 100_000) as i32;
                    [s, -s]
                })
                .collect()
        };
        let decoder = |rate: u32, pcm: &[i32]| {
            Decoder::media(
                Box::new(std::io::Cursor::new(crate::mixer::tests::wav_32bit_stereo(
                    rate, pcm,
                ))),
                Duration::ZERO,
                false,
            )
            .unwrap()
        };
        let a_pcm = pcm(FRAMES_A, 11);
        let b_pcm = pcm(FRAMES_B, 53);
        let analysis = || {
            Arc::new(lyra_core::SongAnalysis {
                mixable: true,
                duration: 6.0,
                beats: (0..12).map(|k| k as f64 * 0.5).collect(),
                bars: (0..12).map(|k| k as f64 * 0.5).step_by(4).collect(),
                phrases: vec![0.0],
                loudness: vec![
                    -10.0, -10.0, -10.0, -10.0, -10.0, -10.0, -10.0, -10.0, -45.0, -80.0, -80.0,
                    -80.0,
                ],
                ..Default::default()
            })
        };
        let outputs = [
            Output {
                exclusive: true,
                ..Output::default()
            },
            Output {
                bit_perfect: true,
                ..Output::default()
            }
            .without_processing(),
        ];
        for output in outputs {
            let duration = Some(Duration::from_secs(6));
            let controls = Controls::new(
                &output,
                decoder(RATE_A, &a_pcm).format(),
                Some("a".into()),
                duration,
            );
            controls.queue_next(QueuedTrack {
                track_id: "b".into(),
                decoder: decoder(RATE_B, &b_pcm),
                mode: TransitionMode::AutoMix,
                same_album: false,
                duration,
                loudness: None,
                analyses: Some((analysis(), analysis())),
            });
            let (writer, reader) = RingBuffer::new(8 * RATE_A as usize * 2);
            let (gains, gain_rx) = RingBuffer::new(32);
            let fed = feed(
                decoder(RATE_A, &a_pcm),
                writer,
                gains,
                &controls,
                Vec::new(),
                true,
                0,
                Some("a".into()),
                0,
                Duration::ZERO,
                duration,
                None,
                RATE_A,
                2,
                &FeedSync::new(false),
            )
            .unwrap();
            let Fed::NextTrackFormat {
                mut next,
                carry,
                b_offset,
                ..
            } = fed
            else {
                panic!("expected a native-format boundary handoff");
            };
            assert!(carry.is_empty(), "Track B intro must not be skipped");
            assert!(b_offset.is_zero());
            assert_eq!(next.decoder.format().rate, RATE_B);
            let played = hear(&controls, reader, gain_rx, |_| {});
            let a_left: Vec<i32> = a_pcm.iter().step_by(2).copied().collect();
            assert_eq!(played, a_left, "Track A was cut, faded, or resampled");
            let mut remaining = Vec::new();
            while let Some(block) = next.decoder.next_pcm().unwrap() {
                remaining.extend_from_slice(block.samples);
            }
            assert_eq!(remaining, b_pcm, "Track B was trimmed or resampled");
        }
    }

    #[test]
    fn mixed_rate_automix_fallback_uses_target_rate_tempo_analysis() {
        fn clicks(rate: u32, bpm: f64, secs: usize) -> Vec<i32> {
            let frames = rate as usize * secs;
            let period = 60.0 / bpm * f64::from(rate);
            (0..frames)
                .flat_map(|i| {
                    let dt = (i as f64).rem_euclid(period) / f64::from(rate);
                    let env = (-dt / 0.02).exp();
                    let x = env * (2.0 * std::f64::consts::PI * 180.0 * dt).sin() * 0.4;
                    let s = (x * 2_143_000_000.0) as i32;
                    [s, s]
                })
                .collect()
        }
        const RATE_A: u32 = 44_100;
        const RATE_B: u32 = 96_000;
        let a = clicks(RATE_A, 120.0, 12);
        let b_native = clicks(RATE_B, 120.0, 12);
        let wav = |rate: u32, pcm: &[i32]| {
            let bytes = crate::mixer::tests::wav_32bit_stereo(rate, pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
        };
        let mut b = wav(RATE_B, &b_native);
        b.matched_rate(RATE_A).unwrap();
        let mut head = Vec::new();
        while head.len() / 2 < RATE_A as usize * 12 {
            let Some(block) = b.next_pcm().unwrap() else {
                break;
            };
            head.extend_from_slice(block.samples);
        }
        let plan = crate::automix::plan_transition(
            &a,
            12 * RATE_A as usize,
            &head,
            RATE_A,
            Some(12 * RATE_A as usize),
            2,
            false,
        );
        assert!(plan.beat_matched, "mixed-rate AutoMix was not beat matched");
        let ta = plan.tempo_a.expect("tempo A");
        let tb = plan.tempo_b.expect("tempo B");
        assert!((ta.bpm - 120.0).abs() < 3.0, "tempo A {}", ta.bpm);
        assert!((tb.bpm - 120.0).abs() < 3.0, "tempo B {}", tb.bpm);
        assert!(plan.overlap_frames_a >= 3 * RATE_A as usize);
    }

    #[test]
    fn scheduled_gain_and_partial_final_hop_with_both_processors() {
        let settings = SingAlongSettings {
            enabled: true,
            vocal_level: 0.,
        };
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let boundary = rate as usize / 12 + 11;
            for len in [1, 57, boundary + 2031] {
                let source = [100_000, -100_000].repeat(len);
                let mut pending = PendingGains::default();
                pending.push(ScheduledGain {
                    at_frame: boundary as u64,
                    mix_db: -6.020_6,
                    song_db: None,
                });
                let quieter = Equalizer {
                    preamp_db: -6.020_6,
                    ..Equalizer::default()
                };
                let played = play_through(
                    &source,
                    2,
                    &mut pending,
                    &mut GainNormalizer::new(rate, true, 0.),
                    &mut VocalReducer::new(rate, settings),
                    &mut EqFilter::with_settings(rate, Some(&quieter)),
                    |_, _, _| {},
                );
                assert_eq!(played.len(), source.len());
                for (i, &[l, r]) in played.as_chunks::<2>().0.iter().enumerate() {
                    let want = if i < boundary { 50_000 } else { 25_000 };
                    assert!(
                        (l - want).abs() <= 2 && (r + want).abs() <= 2,
                        "{rate} Hz frame {i}: {l}, {r}"
                    );
                }
            }
        }
    }

    #[test]
    fn fixed_match_gain_runs_only_when_sound_check_is_off() {
        let fmt = crate::Format {
            codec: "atmos",
            rate: 48_000,
            channels: 2,
        };
        let output = Output {
            loudness: Some(crate::Loudness {
                integrated_lufs: -18.0,
                peak: None,
            }),
            loudness_match: Some(crate::LoudnessMatch { gain_db: 4.0 }),
            ..Output::default()
        };
        let controls = Controls::new(&output, fmt, None, None);
        assert_eq!(controls.effective_loudness(), (true, 4.0));
        assert_eq!(controls.loudness_update_for_rt(), (true, 4.0, None, true));
        // Sound Check takes priority over the fixed match.
        controls.set_loudness_norm(true, -16.0);
        let (enabled, gain) = controls.effective_loudness();
        assert!(enabled);
        assert!((gain - 2.0).abs() < 0.01, "Sound Check gain {gain}");
        controls.set_loudness_norm(false, -16.0);
        assert_eq!(controls.effective_loudness(), (true, 4.0));

        // Without a match, Sound Check off stays a true bypass.
        let plain = Controls::new(&Output::default(), fmt, None, None);
        assert_eq!(plain.effective_loudness(), (false, 0.0));
        assert!(!plain.loudness_linear());
        assert_eq!(plain.loudness_update_for_rt(), (false, 0.0, None, false));

        // Bit-perfect clears and ignores the fixed match.
        let bit_perfect = Output {
            bit_perfect: true,
            loudness_match: Some(crate::LoudnessMatch { gain_db: 4.0 }),
            ..Output::default()
        }
        .without_processing();
        let controls = Controls::new(&bit_perfect, fmt, None, None);
        assert_eq!(controls.effective_loudness(), (false, 0.0));
        assert_eq!(controls.loudness_update_for_rt(), (false, 0.0, None, false));
    }

    #[test]
    fn initial_fixed_match_gain_renders_from_the_first_frame() {
        const RATE: u32 = 48_000;
        const LEVEL: i32 = 100_000_000;
        let pcm = vec![LEVEL; 2 * RATE as usize / 2];
        let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, &pcm);
        let decoder =
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap();
        let output = Output {
            loudness_match: Some(crate::LoudnessMatch { gain_db: 4.0 }),
            ..Output::default()
        };
        let controls = Controls::new(&output, decoder.format(), Some("a".into()), None);
        assert_eq!(controls.effective_loudness(), (true, 4.0));
        let (_, reader, gain_rx) = feed_short(decoder, &controls);
        let played = hear(&controls, reader, gain_rx, |_| {});
        let want = (f64::from(LEVEL) * 10.0_f64.powf(4.0 / 20.0)).round() as i32;
        assert!(
            (played[0] - want).abs() <= 2,
            "first frame {} != {want}",
            played[0]
        );
        let tail = *played.last().unwrap();
        assert!((tail - want).abs() <= 2, "tail {tail} != {want}");
    }

    #[test]
    fn queued_fixed_match_gain_takes_over_when_sound_check_is_off() {
        const RATE: u32 = 48_000;
        const LEVEL: i32 = 200_000_000;
        let flat = || {
            let pcm = vec![LEVEL; 2 * RATE as usize * 3 / 2];
            let bytes = crate::mixer::tests::wav_32bit_stereo(RATE, &pcm);
            Decoder::media(Box::new(std::io::Cursor::new(bytes)), Duration::ZERO, false).unwrap()
        };
        let a = flat();
        let controls = Controls::new(&Output::default(), a.format(), Some("a".into()), None);
        let b = flat().with_loudness_match(Some(crate::LoudnessMatch { gain_db: 3.0 }));
        controls.queue_next(QueuedTrack {
            track_id: "b".into(),
            decoder: b,
            mode: lyra_core::TransitionMode::Gapless,
            same_album: false,
            duration: None,
            loudness: None,
            analyses: None,
        });
        let (_, reader, gain_rx) = feed_short(a, &controls);
        // The queued match turns on processing before its boundary is heard.
        assert_eq!(controls.effective_loudness(), (true, 0.0));
        let played = hear(&controls, reader, gain_rx, |_| {});
        assert_eq!(played[0], LEVEL, "first track stays at unity");
        let boost = 10.0_f64.powf(3.0 / 20.0);
        let want = (f64::from(LEVEL) * boost).round() as i32;
        let boundary = RATE as usize * 3 / 2;
        assert_eq!(played[boundary - 1], LEVEL);
        assert!((played[boundary] - want).abs() <= 2);
        let tail = *played.last().unwrap();
        assert!(
            (tail - want).abs() <= 2,
            "queued match tail {tail}, expected {want}"
        );
        assert_eq!(controls.active_track_id().as_deref(), Some("b"));
        assert_eq!(controls.effective_loudness(), (true, 3.0));

        controls.set_loudness_norm(true, -16.0);
        assert!(controls.effective_loudness().0);
        controls.set_loudness_norm(false, -16.0);
        assert_eq!(controls.effective_loudness(), (true, 3.0));
    }

    #[test]
    fn a_handoff_between_atmos_and_stereo_updates_fixed_match_gain() {
        let mut song = atmos().with_loudness_match(Some(crate::LoudnessMatch { gain_db: 3.0 }));
        let stereo = tone(48_000, 8).with_loudness_match(None);
        song.handoff().offer(stereo, Duration::from_millis(320));
        let output = Output {
            loudness_match: Some(crate::LoudnessMatch { gain_db: 3.0 }),
            ..Output::default()
        };
        let controls = Controls::new(&output, song.format(), None, None);
        assert_eq!(controls.effective_loudness(), (true, 3.0));
        let (fed, reader, gain_rx) = feed_short(song, &controls);
        assert!(matches!(fed, Fed::End));
        let switch = 320 * 48;
        let mut checked_after = false;
        let played = hear(&controls, reader, gain_rx, |frames| {
            if frames < switch {
                assert_eq!(controls.effective_loudness(), (true, 3.0));
            } else if frames >= switch + 4 * QUANTUM {
                assert_eq!(controls.effective_loudness(), (false, 0.0));
                checked_after = true;
            }
        });
        assert!(played.len() > switch + 4 * QUANTUM);
        assert!(checked_after, "did not reach the stereo rendition");
        // The stereo rendition is back at unity, not left at the Atmos match gain.
        let peak = played[played.len() - 480..]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        let peak = f64::from(peak) / 2_147_483_648.0;
        assert!(peak < 0.30, "stereo tail peak {peak}");
    }
}
