//! Playback through WASAPI, Windows' audio interface.
//!
//! Normally Windows mixes Lyra with other apps and converts to the rate the device is set to.
//! An exclusive stream has the device to itself, at the song's own rate and unmixed.

use super::{
    FeedSync, Interrupted, LoudnessUpdate, PendingGains, RenderState, ResetOnDrop, ReturnedRt,
    RtState, ScheduledGain, TIMEOUT, prefill_frames, render_frames, update_gains,
};
use crate::devices::{self, Com};
use crate::{
    Controls, EqFilter, Equalizer, Error, GainNormalizer, Output, Result, SingAlongSettings,
    VocalReducer, lock, volume_gain,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, E_INVALIDARG, E_OUTOFMEMORY, HANDLE, S_OK, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_ERROR, AUDCLNT_E_BUFFER_SIZE_ERROR, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_E_BUFFER_TOO_LARGE, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_INVALID_DEVICE_PERIOD, AUDCLNT_E_RESOURCES_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_BACK_LEFT, SPEAKER_BACK_RIGHT, SPEAKER_FRONT_CENTER,
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, SPEAKER_LOW_FREQUENCY, SPEAKER_SIDE_LEFT,
    SPEAKER_SIDE_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoTaskMemFree};
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority, CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows::core::{HRESULT, PCWSTR, w};

/// How much audio waits in the device's buffer, in Windows' unit of 100 ns. The thread that fills
/// it also announces song changes, so it gets time to spare. The position counts what was handed
/// over, so lyrics run this much ahead.
const SHARED_BUFFER: i64 = 50 * 10_000;
const EXCLUSIVE_BUFFER: i64 = 20 * 10_000;
/// How often to look whether another output became the default.
const DEFAULT_CHECK: Duration = Duration::from_secs(1);
/// Consecutive transient `AUDCLNT_E_BUFFER_ERROR` replies tolerated before failing the stream.
const MAX_BUFFER_ERRORS: u32 = 5;

/// Something to wait for: the device wants audio, or a control changed.
struct Event(HANDLE);

impl Event {
    /// One that resets itself when a wait ends on it.
    fn new() -> Result<Event> {
        // SAFETY: an unnamed event.
        Ok(Event(unsafe { CreateEventW(None, false, false, None) }?))
    }

    fn reset(&self) {
        // SAFETY: a live event.
        let _ = unsafe { ResetEvent(self.0) };
    }
}

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: this value's handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Wakes the output loop for a control change.
pub(crate) struct Waker(Arc<Event>);

impl Waker {
    /// Named like the sender that does this for PipeWire.
    pub(crate) fn send(&self, (): ()) -> windows::core::Result<()> {
        // SAFETY: a live event.
        unsafe { SetEvent(self.0.0) }
    }
}

/// Raises this thread above ordinary ones while it plays.
struct Priority(Option<HANDLE>);

impl Priority {
    fn raise() -> Priority {
        let mut task = 0;
        // SAFETY: a static name and an out slot; handle is live if Ok.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok();
        if let Some(h) = handle {
            // SAFETY: a live MMCSS task handle on this thread.
            let _ = unsafe { AvSetMmThreadPriority(h, AVRT_PRIORITY_CRITICAL) };
        }
        Priority(handle)
    }
}

impl Drop for Priority {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: undoes `raise` on the same thread.
            let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
        }
    }
}

/// How samples lie in the device's buffer. Lyra's are 32-bit integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Samples {
    /// 32 valid bits in 4 bytes.
    Wide,
    /// 24 valid bits in the upper 3 bytes of 4; low padding byte zeroed.
    Wide24,
    /// 24 bits in 3 bytes.
    Packed,
    Short,
}

impl Samples {
    fn bytes(self) -> usize {
        match self {
            Samples::Wide | Samples::Wide24 => 4,
            Samples::Packed => 3,
            Samples::Short => 2,
        }
    }

    /// Writes `samples`, little-endian 32-bit integers, in this layout.
    fn write(self, samples: &[u8], out: &mut [u8]) {
        if self == Samples::Wide24 {
            for (s, o) in samples
                .as_chunks::<4>()
                .0
                .iter()
                .zip(out.as_chunks_mut::<4>().0.iter_mut())
            {
                // 24-in-32 keeps the upper 3 bytes and must zero the padding byte.
                o[0] = 0;
                o[1..].copy_from_slice(&s[1..]);
            }
            return;
        }
        let n = self.bytes();
        for (s, o) in samples
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.chunks_exact_mut(n))
        {
            // The upper bytes come last.
            o.copy_from_slice(&s[4 - n..]);
        }
    }
}

fn format_with_mask(
    rate: u32,
    channels: u8,
    samples: Samples,
    valid: u16,
    rear_51: bool,
) -> Result<WAVEFORMATEXTENSIBLE> {
    let front = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
    let middle = SPEAKER_FRONT_CENTER | SPEAKER_LOW_FREQUENCY;
    let side = SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;
    let back = SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT;
    // Windows puts back before side, as Lyra's eight channels are ordered.
    let mask = match channels {
        1 => SPEAKER_FRONT_CENTER,
        2 => front,
        6 if rear_51 => front | middle | back,
        6 => front | middle | side,
        8 => front | middle | side | back,
        _ => {
            return Err(Error::Output(format!(
                "unsupported channel count {channels}"
            )));
        }
    };
    let align = u16::from(channels) * samples.bytes() as u16;
    Ok(WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels.into(),
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(align),
            nBlockAlign: align,
            wBitsPerSample: samples.bytes() as u16 * 8,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid,
        },
        dwChannelMask: mask,
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    })
}

fn format(rate: u32, channels: u8, samples: Samples, valid: u16) -> Result<WAVEFORMATEXTENSIBLE> {
    format_with_mask(rate, channels, samples, valid, false)
}

fn legacy_pcm_format(rate: u32, channels: u8, samples: Samples) -> WAVEFORMATEX {
    let align = u16::from(channels) * samples.bytes() as u16;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels.into(),
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * u32::from(align),
        nBlockAlign: align,
        wBitsPerSample: samples.bytes() as u16 * 8,
        cbSize: 0,
    }
}

/// An open device.
struct Stream {
    /// The device's id and name.
    id: String,
    name: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    samples: Samples,
    rate: u32,
    /// Frames the device's buffer holds.
    buffer: u32,
    /// Frames to ask the decoder for at once: what it has ready when playback starts.
    most: u32,
    /// Additional device/mixer latency beyond the endpoint buffer(s).
    latency: Duration,
    /// How long the last frame handed over takes to come out: through the buffer, then through
    /// Windows' mixer and the device.
    drain: Duration,
    exclusive: bool,
    /// Signalled by the device. Each stream has its own, so none hears of another's device.
    wants_audio: Event,
}

/// Whether the device is gone, rather than busy or unable to play the song.
fn is_loss(e: &windows::core::Error) -> bool {
    [
        AUDCLNT_E_DEVICE_INVALIDATED,
        AUDCLNT_E_RESOURCES_INVALIDATED,
        AUDCLNT_E_SERVICE_NOT_RUNNING,
    ]
    .contains(&e.code())
}

impl Stream {
    fn open(
        all: &IMMDeviceEnumerator,
        output: &Output,
        rate: u32,
        channels: u8,
        precision: Option<u16>,
    ) -> Result<Stream> {
        let wants_audio = Event::new()?;
        let device = match &output.target {
            Some(id) => {
                let id: Vec<u16> = id.encode_utf16().chain([0]).collect();
                // SAFETY: a NUL-terminated id.
                unsafe { all.GetDevice(PCWSTR(id.as_ptr())) }?
            }
            None => devices::default_device(all)?,
        };
        let (client, samples, exclusive_period) = if output.exclusive {
            let (client, samples, period) = exclusive(
                &device,
                rate,
                channels,
                precision.filter(|_| output.bit_perfect),
            )?;
            (client, samples, Some(period))
        } else {
            (
                shared(&device, output, rate, channels)?,
                Samples::Wide,
                None,
            )
        };
        // SAFETY: an initialised client and a live event.
        let (render, buffer, latency, default_period) = unsafe {
            client.SetEventHandle(wants_audio.0)?;
            let latency = client.GetStreamLatency().unwrap_or(0);
            let default_period = if output.exclusive {
                0
            } else {
                let mut period = 0;
                let _ = client.GetDevicePeriod(Some(&mut period), None);
                period
            };
            (
                client.GetService()?,
                client.GetBufferSize()?,
                latency,
                default_period,
            )
        };
        let id = devices::id(&device)?;
        let name = devices::name(&device).unwrap_or_else(|| "Audio output".into());
        if output.exclusive {
            log::info!(
                "WASAPI exclusive on {name} at {rate} Hz {channels} ch ({samples:?}, {buffer} frames, {:.1} ms period)",
                exclusive_period.unwrap_or(0) as f64 / 10_000.0
            );
        }
        // An exclusive stream double-buffers `buffer` frames; `GetStreamLatency` adds the
        // device delay without double-counting the period.
        let latency = Duration::from_nanos((latency + default_period).max(0) as u64 * 100);
        let drain = crate::frames_time(u64::from(buffer) * (1 + u64::from(output.exclusive)), rate)
            + latency;
        Ok(Stream {
            id,
            name,
            client,
            render,
            samples,
            rate,
            buffer,
            most: prefill_frames(rate) as u32,
            latency,
            drain,
            exclusive: output.exclusive,
            wants_audio,
        })
    }

    /// An event-driven exclusive endpoint can still accept a whole packet when its
    /// padding query fails. Device loss must still reach the player, even while paused.
    fn padding(&self) -> windows::core::Result<Option<u32>> {
        // SAFETY: a live client.
        match unsafe { self.client.GetCurrentPadding() } {
            Ok(frames) => Ok(Some(frames)),
            Err(e) if self.exclusive && !is_loss(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn check(&self) -> windows::core::Result<()> {
        self.padding().map(drop)
    }

    /// Presentation delay for a packet of `frames` submitted when `padding_before` frames were
    /// already queued ahead of it.
    fn packet_delay(&self, frames: u32, padding_before: Option<u32>) -> Duration {
        if self.exclusive
            && let Some(p) = padding_before
            && p < self.buffer
        {
            return crate::frames_time(u64::from(p) + u64::from(frames), self.rate) + self.latency;
        }
        self.drain
    }

    /// Writes one chunk of `frames` into the endpoint buffer. Returns `false` if an exclusive
    /// buffer is already full (`AUDCLNT_E_BUFFER_TOO_LARGE`) without consuming any source audio.
    /// The packet is silent if Pause or Stop has been pressed since the loop last looked.
    fn fill_once(
        &self,
        frames: u32,
        delay: Duration,
        rt: &mut RtState,
        scratch: &mut Vec<u8>,
        gain: &mut Ramp<'_>,
        controls: &Controls,
    ) -> windows::core::Result<bool> {
        if frames == 0 {
            return Ok(false);
        }
        // SAFETY: a live stream; the buffer is written within its size and released once.
        unsafe {
            let out = match self.render.GetBuffer(frames) {
                // A signal left over from before a pause or a second fill when already caught up.
                Err(e) if self.exclusive && e.code() == AUDCLNT_E_BUFFER_TOO_LARGE => {
                    return Ok(false);
                }
                out => out?,
            };
            let count = frames as usize * rt.channels;
            scratch.resize(count * 4, 0);
            let held = controls.is_stopped() || controls.is_paused();
            rt.fill(scratch, self.rate, delay, held);
            gain.apply(scratch, rt.channels);
            let out = std::slice::from_raw_parts_mut(out, count * self.samples.bytes());
            self.samples.write(scratch, out);
            self.render.ReleaseBuffer(frames, 0)?;
            Ok(true)
        }
    }

    /// Fills the free part of the device's buffer from `rt`, at `gain`. Returns `true` when at
    /// least one packet was submitted. In exclusive mode, catches up with a second buffer if a
    /// late wake-up left fewer than one full buffer queued.
    fn fill(
        &self,
        rt: &mut RtState,
        scratch: &mut Vec<u8>,
        gain: &mut Ramp<'_>,
        primed: bool,
        late_wakeups: &mut u32,
        controls: &Controls,
    ) -> windows::core::Result<bool> {
        if self.exclusive {
            let padding = self.padding()?;
            let first_delay = self.packet_delay(self.buffer, padding);
            if !self.fill_once(self.buffer, first_delay, rt, scratch, gain, controls)? {
                return Ok(false);
            }
            // WASAPI's auto-reset event collapses missed periods into one wakeup. If reliable
            // padding shows fewer than one full buffer was queued, fill the second buffer right
            // away to restore double-buffer headroom instead of cascading underruns.
            if let Some(p) = padding
                && p < self.buffer
            {
                let second_delay =
                    self.packet_delay(self.buffer, Some(p.saturating_add(self.buffer)));
                match self.fill_once(self.buffer, second_delay, rt, scratch, gain, controls) {
                    Ok(true) if primed => {
                        *late_wakeups = late_wakeups.wrapping_add(1);
                    }
                    Ok(_) => {}
                    // Primary packet already succeeded; defer transient speculative buffer errors
                    // to the next device event instead of aborting playback.
                    Err(e) if e.code() == AUDCLNT_E_BUFFER_ERROR => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(true)
        } else {
            // SAFETY: a live stream.
            let padding = unsafe { self.client.GetCurrentPadding()? };
            let frames = self.buffer.saturating_sub(padding).min(self.most);
            self.fill_once(frames, self.drain, rt, scratch, gain, controls)
        }
    }
}

fn shared(device: &IMMDevice, output: &Output, rate: u32, channels: u8) -> Result<IAudioClient> {
    let format = format(rate, channels, Samples::Wide, 32)?;
    // SAFETY: a live device; the formats live through the calls.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        if output.strict_rate {
            let mix = client.GetMixFormat()?;
            let device_rate = (*mix).nSamplesPerSec;
            CoTaskMemFree(Some(mix.cast()));
            if device_rate != rate {
                return Err(Error::Output(format!(
                    "the device runs at {device_rate} Hz and the song is {rate} Hz"
                )));
            }
        }
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            SHARED_BUFFER,
            0,
            &format.Format,
            None,
        )?;
        Ok(client)
    }
}

fn exclusive_formats(precision: Option<u16>) -> impl Iterator<Item = (Samples, u16)> {
    let mut formats = [
        (Samples::Wide, 32),
        (Samples::Wide24, 24),
        (Samples::Packed, 24),
        (Samples::Short, 16),
    ];
    if precision.is_some() {
        formats.sort_by_key(|&(_, valid)| valid);
    }
    formats
        .into_iter()
        .filter(move |&(_, valid)| precision.is_none_or(|bits| valid >= bits))
}

fn exclusive_period_candidates(default_period: i64, min_period: i64) -> Vec<i64> {
    let floor = min_period.max(1);
    let baseline = EXCLUSIVE_BUFFER.max(floor);
    let mut periods = Vec::with_capacity(8);
    if default_period > 0 {
        // Prefer the smallest multiple of `default_period` >= 20 ms, stepping down by
        // `default_period`, while always keeping the 20 ms baseline, `default_period`, and `floor`.
        let top_mult = (EXCLUSIVE_BUFFER + default_period - 1) / default_period;
        let step_count = top_mult.min(4);
        for i in 0..step_count {
            let p = (default_period * (top_mult - i)).max(floor);
            periods.push(p);
        }
        periods.push(default_period.max(floor));
    }
    periods.push(baseline);
    periods.push(floor);
    periods.sort_unstable_by(|a, b| b.cmp(a));
    periods.dedup();
    periods
}

fn frames_to_hns(frames: u32, rate: u32, ceil: bool) -> i64 {
    let num = u128::from(frames) * 10_000_000;
    let den = u128::from(rate.max(1));
    let bias = if ceil { den - 1 } else { den / 2 };
    ((num + bias) / den) as i64
}

fn try_open_exclusive(
    device: &IMMDevice,
    fmt: &WAVEFORMATEX,
    rate: u32,
    periods: &[i64],
) -> windows::core::Result<std::result::Result<(IAudioClient, i64), HRESULT>> {
    // SAFETY: a live device; `fmt` lives through the calls.
    let supported = unsafe {
        let probe: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        probe.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, fmt, None)
    };
    if supported != S_OK {
        return Ok(Err(if supported.is_err() {
            supported
        } else {
            AUDCLNT_E_UNSUPPORTED_FORMAT
        }));
    }

    let open = |period: i64| -> windows::core::Result<(IAudioClient, HRESULT)> {
        // SAFETY: a live device; `fmt` lives through the calls.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let r = client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                period,
                period,
                fmt,
                None,
            );
            Ok((client, r.err().map_or(HRESULT(0), |e| e.code())))
        }
    };

    let mut last_code = AUDCLNT_E_UNSUPPORTED_FORMAT;
    for &requested in periods {
        let (mut client, mut code) = open(requested)?;
        let mut chosen = requested;
        if code == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
            // The failed client knows the nearest size the device takes.
            // SAFETY: allowed after this error alone.
            let frames = unsafe { client.GetBufferSize() }?;
            drop(client);
            let rounded = frames_to_hns(frames, rate, false);
            chosen = rounded;
            (client, code) = open(rounded)?;
            if code == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                let ceiled = frames_to_hns(frames, rate, true);
                if ceiled != rounded {
                    drop(client);
                    chosen = ceiled;
                    (client, code) = open(ceiled)?;
                }
            }
        }
        match code {
            HRESULT(0) => return Ok(Ok((client, chosen))),
            AUDCLNT_E_BUFFER_SIZE_ERROR
            | AUDCLNT_E_INVALID_DEVICE_PERIOD
            | AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
            | E_OUTOFMEMORY => {
                last_code = code;
            }
            _ => return Ok(Err(code)),
        }
    }
    Ok(Err(last_code))
}

/// The device to itself, at the song's rate and with enough valid bits.
fn exclusive(
    device: &IMMDevice,
    rate: u32,
    channels: u8,
    precision: Option<u16>,
) -> Result<(IAudioClient, Samples, i64)> {
    let (mut default_period, mut shortest) = (0, 0);
    // SAFETY: a live device and out slots.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.GetDevicePeriod(Some(&mut default_period), Some(&mut shortest))?;
    }
    let periods = exclusive_period_candidates(default_period, shortest);
    for (samples, valid) in exclusive_formats(precision) {
        let ext = format(rate, channels, samples, valid)?;
        let legacy = (channels <= 2 && matches!(samples, Samples::Short | Samples::Packed))
            .then(|| legacy_pcm_format(rate, channels, samples));
        let rear_51 = (channels == 6)
            .then(|| format_with_mask(rate, channels, samples, valid, true))
            .transpose()?;
        let candidates = std::iter::once(&ext.Format)
            .chain(legacy.as_ref())
            .chain(rear_51.as_ref().map(|f| &f.Format));
        for fmt in candidates {
            match try_open_exclusive(device, fmt, rate, &periods)? {
                Ok((client, period)) => return Ok((client, samples, period)),
                Err(AUDCLNT_E_DEVICE_IN_USE) => {
                    return Err(Error::Output(
                        "another app has the audio device to itself".into(),
                    ));
                }
                Err(
                    AUDCLNT_E_UNSUPPORTED_FORMAT
                    | E_INVALIDARG
                    | AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
                    | AUDCLNT_E_BUFFER_SIZE_ERROR
                    | AUDCLNT_E_INVALID_DEVICE_PERIOD
                    | E_OUTOFMEMORY,
                ) => {}
                Err(code) => {
                    code.ok()?;
                }
            }
        }
    }
    Err(Error::Output(if let Some(precision) = precision {
        format!(
            "the device cannot play {rate} Hz, {precision}-bit, {channels}-channel audio in bit-perfect mode"
        )
    } else {
        format!("the device does not take {rate} Hz with {channels} channels in exclusive mode")
    }))
}

/// The volume, applied to samples: Windows has no per-stream volume for exclusive streams.
struct Gain(f32);

impl Gain {
    /// Moves to `volume`'s gain over this buffer, so that a change doesn't click. A gain of
    /// exactly 1 leaves samples untouched.
    fn to(&mut self, volume: f32) -> Ramp<'_> {
        Ramp {
            from: self.0,
            to: volume_gain(volume),
            gain: self,
        }
    }
}

struct Ramp<'a> {
    from: f32,
    to: f32,
    gain: &'a mut Gain,
}

impl Ramp<'_> {
    fn apply(&mut self, samples: &mut [u8], channels: usize) {
        let (from, to) = (f64::from(self.from), f64::from(self.to));
        self.gain.0 = self.to;
        self.from = self.to;
        if from == 1.0 && to == 1.0 {
            return;
        }
        let frames = samples.len() / (channels * 4);
        for (i, frame) in samples.chunks_exact_mut(channels * 4).enumerate() {
            let gain = from + (to - from) * (i + 1) as f64 / frames as f64;
            for s in frame.as_chunks_mut::<4>().0 {
                *s = ((f64::from(i32::from_le_bytes(*s)) * gain) as i32).to_le_bytes();
            }
        }
    }
}

/// The control loop's side of the settings that change while a song plays.
struct Settings {
    norm: (Producer<LoudnessUpdate>, u64),
    sing: (Producer<SingAlongSettings>, u64),
    eq: (Producer<Option<Equalizer>>, u64),
}

impl Settings {
    /// Hands changed settings to the realtime thread, which takes them up at its next buffer.
    fn sync(&mut self, controls: &Controls) {
        let version = controls.loudness_version.load(Ordering::Acquire);
        if version != self.norm.1 && self.norm.0.push(controls.loudness_update()).is_ok() {
            self.norm.1 = version;
        }
        let version = controls.sing_along_version.load(Ordering::Acquire);
        if version != self.sing.1 && self.sing.0.push(controls.sing_along()).is_ok() {
            self.sing.1 = version;
        }
        let version = controls.equalizer_version.load(Ordering::Acquire);
        if version != self.eq.1 && self.eq.0.push(controls.equalizer()).is_ok() {
            self.eq.1 = version;
        }
    }
}

impl RtState {
    /// The realtime side of a stream, the way to change its settings, and where its unplayed
    /// audio goes when it is dropped.
    #[allow(clippy::too_many_arguments)]
    fn new(
        rate: u32,
        channels: usize,
        reader: Consumer<i32>,
        gain_sched_rx: Consumer<ScheduledGain>,
        pending_gains: PendingGains,
        mut vocal_reducer: VocalReducer,
        mut eq: EqFilter,
        sync: Arc<FeedSync>,
        controls: &Controls,
    ) -> (RtState, Settings, Rc<Cell<Option<ReturnedRt>>>) {
        let norm_seen = controls.loudness_version.load(Ordering::Acquire);
        let (norm_enabled, norm_gain_db) = controls.effective_loudness();
        let normalizer = GainNormalizer::new(rate, norm_enabled, norm_gain_db);
        let (norm_tx, norm_rx) = RingBuffer::<LoudnessUpdate>::new(16);

        let sing_seen = controls.sing_along_version.load(Ordering::Acquire);
        vocal_reducer.set(controls.sing_along());
        controls.sing_along_bypassed.store(
            vocal_reducer.is_source_bypassed(channels),
            Ordering::Release,
        );
        let (sing_tx, sing_rx) = RingBuffer::<SingAlongSettings>::new(16);

        let eq_seen = controls.equalizer_version.load(Ordering::Acquire);
        eq.set(controls.equalizer().as_ref());
        let (eq_tx, eq_rx) = RingBuffer::<Option<Equalizer>>::new(16);

        let returned = Rc::new(Cell::new(None));
        let state = RtState {
            reader: Some(reader),
            gain_sched_rx: Some(gain_sched_rx),
            pending_gains,
            returned: returned.clone(),
            channels,
            norm_rx,
            normalizer,
            sing_rx,
            vocal_reducer: Some(vocal_reducer),
            sing_along_bypassed: controls.sing_along_bypassed.clone(),
            eq_rx,
            eq: Some(eq),
            shared: Arc::new(RenderState::new(sync, controls)),
        };
        let settings = Settings {
            norm: (norm_tx, norm_seen),
            sing: (sing_tx, sing_seen),
            eq: (eq_tx, eq_seen),
        };
        (state, settings, returned)
    }

    /// What the PipeWire callback in `render_stream` does for one buffer; keep them alike. Fills
    /// `dst`, whole frames of interleaved little-endian 32-bit samples, with the next
    /// audio, or with silence while there is none or it is `held`. The last frame comes out in
    /// `delay`.
    fn fill(&mut self, dst: &mut [u8], rate: u32, delay: Duration, held: bool) {
        let rt = self;
        let s = &rt.shared;
        let stride = rt.channels * size_of::<i32>();
        let n = dst.len() / stride;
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
            eq.set(next_eq.as_ref());
        }
        if held || s.hold.load(Ordering::Acquire) {
            // Pausing: buffers still queued are dropped when the stream goes inactive, so let
            // those be silence.
            dst.fill(0);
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
            dst.fill(0);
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
            dst,
        );
        rt.sing_along_bypassed
            .store(vocal.is_source_bypassed(rt.channels), Ordering::Relaxed);
        // Complete the last buffer with silence, outside the source frames.
        dst[written_frames * stride..].fill(0);
        if written_frames > 0 {
            let length = crate::frames_time(written_frames as u64, rate);
            let trailing = crate::frames_time((n - written_frames) as u64, rate);
            s.in_flight.add(
                written_frames as u64,
                length,
                delay.saturating_sub(trailing),
            );
        }
        if s.sync.done.load(Ordering::Acquire)
            && reader.slots() < rt.channels
            && vocal.held_frames() == 0
        {
            s.ended.store(true, Ordering::Release);
        }
    }
}

/// Polls the system's default output on a background thread so the audio render thread never
/// stalls on COM RPC calls.
struct DefaultWatcher {
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<String>>>,
    thread: Option<thread::Thread>,
}

impl DefaultWatcher {
    fn start(initial: String, changed: Arc<Event>) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(Some(initial.clone())));
        let stop_bg = stop.clone();
        let latest_bg = latest.clone();
        let handle = thread::Builder::new()
            .name("lyra-default-device".into())
            .spawn(move || {
                let _com = Com::new();
                let Ok(all) = devices::enumerator() else {
                    return;
                };
                let mut seen = initial;
                while !stop_bg.load(Ordering::Acquire) {
                    thread::park_timeout(DEFAULT_CHECK);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if let Ok(id) = devices::default_device(&all).and_then(|d| devices::id(&d))
                        && id != seen
                    {
                        seen = id.clone();
                        *lock(&latest_bg) = Some(id);
                        // SAFETY: a live event.
                        let _ = unsafe { SetEvent(changed.0) };
                    }
                }
            })
            .ok()?;
        Some(Self {
            stop,
            latest,
            thread: Some(handle.thread().clone()),
        })
    }

    fn latest_if_different(&self, current: &str) -> Option<String> {
        // Don't block the render thread or allocate a device ID for every packet.
        let latest = self.latest.try_lock().ok()?;
        latest.as_ref().filter(|id| id.as_str() != current).cloned()
    }
}

impl Drop for DefaultWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unpark without joining so teardown never blocks on an in-flight COM query.
        if let Some(thread) = self.thread.take() {
            thread.unpark();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_stream(
    rate: u32,
    channels: u8,
    precision: Option<u16>,
    output: Output,
    reader: Consumer<i32>,
    gain_sched_rx: Consumer<ScheduledGain>,
    pending_gains: PendingGains,
    vocal_reducer: VocalReducer,
    eq: EqFilter,
    sync: Arc<FeedSync>,
    controls: &Controls,
) -> Result<Option<Interrupted>> {
    let _com = Com::new();
    let changed = Arc::new(Event::new()?);
    *lock(&controls.wake_tx) = Some(Waker(changed.clone()));
    let _wake_guard = ResetOnDrop(&controls.wake_tx);
    let (rt, settings, returned) = RtState::new(
        rate,
        usize::from(channels).max(1),
        reader,
        gain_sched_rx,
        pending_gains,
        vocal_reducer,
        eq,
        sync.clone(),
        controls,
    );
    // Let decoder errors win if playback fails before any audio is produced.
    while !sync.prefill_ready.load(Ordering::Acquire) && !sync.done.load(Ordering::Acquire) {
        if controls.is_stopped() {
            return Ok(None);
        }
        thread::park_timeout(Duration::from_millis(10));
    }
    if !sync.has_audio.load(Ordering::Acquire) {
        return Ok(None);
    }
    play(
        rate, channels, precision, &output, rt, settings, returned, changed, controls,
    )
}

#[allow(clippy::too_many_arguments)]
fn play(
    rate: u32,
    channels: u8,
    precision: Option<u16>,
    output: &Output,
    mut rt: RtState,
    mut settings: Settings,
    returned: Rc<Cell<Option<ReturnedRt>>>,
    changed: Arc<Event>,
    controls: &Controls,
) -> Result<Option<Interrupted>> {
    let shared = rt.shared.clone();
    let all = devices::enumerator()?;
    let mut stream = Stream::open(&all, output, rate, channels, precision)?;
    let watcher = output
        .target
        .is_none()
        .then(|| DefaultWatcher::start(stream.id.clone(), changed.clone()))
        .flatten();
    let _priority = Priority::raise();
    let mut gain = Gain(volume_gain(controls.volume()));
    let mut scratch = Vec::with_capacity(stream.buffer as usize * rt.channels * 4);
    changed.reset();
    let mut playing = false;
    let mut primed = false;
    let mut hold_since = Instant::now();
    // Whether the device asked for audio, rather than a control ending the wait.
    let mut asked = false;
    let mut ended = None;
    let mut underruns_seen = 0;
    let mut late_wakeups = 0;
    let mut late_wakeups_seen = 0;
    let mut buffer_errors = 0;
    let mut last_progress = Instant::now();
    let channels_usize = rt.channels;
    let mut last_switch_try: Option<(String, Instant)> = None;
    let try_switch_default = |stream: &mut Stream,
                              scratch: &mut Vec<u8>,
                              playing: &mut bool,
                              primed: &mut bool,
                              asked: &mut bool,
                              last_switch_try: &mut Option<(String, Instant)>|
     -> bool {
        let Some(watcher) = &watcher else {
            return false;
        };
        let Some(target) = watcher.latest_if_different(&stream.id) else {
            return false;
        };
        let retry_due = last_switch_try
            .as_ref()
            .is_none_or(|(prev, at)| *prev != target || at.elapsed() >= DEFAULT_CHECK);
        if !retry_due || stream.check().is_err() {
            return false;
        }
        *last_switch_try = Some((target, Instant::now()));
        devices::invalidate_cache();
        if let Ok(next) = Stream::open(&all, output, rate, channels, precision) {
            log::info!("playing on {} now", next.name);
            // SAFETY: a live client.
            let _ = unsafe { stream.client.Stop() };
            *stream = next;
            scratch.reserve(stream.buffer as usize * channels_usize * 4);
            *playing = false;
            *primed = false;
            *asked = false;
            *last_switch_try = None;
            return true;
        }
        false
    };
    while !controls.is_stopped() {
        if !output.bit_perfect {
            settings.sync(controls);
        }
        let paused = controls.is_paused();
        if paused {
            ended = None;
        }
        // Before priming/starting a stopped stream, honor any pending default-device switch first
        // so we don't prime and immediately tear down the old endpoint.
        if !playing
            && !paused
            && ended.is_none()
            && !shared.ended.load(Ordering::Acquire)
            && try_switch_default(
                &mut stream,
                &mut scratch,
                &mut playing,
                &mut primed,
                &mut asked,
                &mut last_switch_try,
            )
        {
            continue;
        }
        let mut waiting_for_prefill = false;
        let mut wrote_packet = false;
        let mut step = || -> windows::core::Result<()> {
            if !playing {
                if paused {
                    return stream.check();
                }
                if stream.exclusive {
                    // Wait until two hardware periods (plus any vocal lookahead) are decoded so
                    // double-buffering never underruns on the opening buffers.
                    let two_periods = stream.buffer as usize * 2;
                    let vocal_need = rt
                        .vocal_reducer
                        .as_ref()
                        .map_or(0, |v| v.frames_needed(two_periods, rt.channels));
                    let need = two_periods.max(vocal_need).min(rate as usize * 2);
                    let ready = shared.sync.done.load(Ordering::Acquire)
                        || rt
                            .reader
                            .as_ref()
                            .is_some_and(|r| r.slots() / rt.channels >= need);
                    if !ready {
                        waiting_for_prefill = true;
                        return stream.check();
                    }
                }
                // Bit-perfect playback is at full volume. Prime with silence so a pause or a
                // newer playback request during startup cannot leak or skip any of the song.
                shared.hold.store(output.bit_perfect, Ordering::Release);
                // The volume may have changed during the pause; there is no sound to ramp from.
                gain = Gain(volume_gain(controls.volume()));
                let initial_frames = if stream.exclusive {
                    stream.buffer
                } else {
                    stream.buffer.min(stream.most)
                };
                let initial_delay = stream.packet_delay(initial_frames, Some(0));
                wrote_packet = stream.fill_once(
                    initial_frames,
                    initial_delay,
                    &mut rt,
                    &mut scratch,
                    &mut gain.to(controls.volume()),
                    controls,
                )?;
                // Opening and priming the device can take longer than the next button press.
                if controls.is_stopped() || (output.bit_perfect && controls.is_paused()) {
                    return Ok(());
                }
                // SAFETY: a live client.
                unsafe { stream.client.Start() }?;
                playing = true;
                primed = false;
                last_progress = Instant::now();
                return Ok(());
            }
            // To pause, follow the queued audio with silence and stop once it is out. Audio left
            // in the buffer would come out at the old volume later, or be lost with the device.
            if shared.hold.swap(paused, Ordering::AcqRel) != paused {
                hold_since = Instant::now();
                last_progress = Instant::now();
                if !paused {
                    gain = Gain(volume_gain(controls.volume()));
                }
            }
            if paused && hold_since.elapsed() >= stream.drain {
                // SAFETY: a live client; stopped, it may drop the silence it still holds.
                unsafe {
                    stream.client.Stop()?;
                    stream.client.Reset()?;
                }
                stream.wants_audio.reset();
                playing = false;
                primed = false;
                return Ok(());
            }
            if asked || !stream.exclusive {
                wrote_packet = stream.fill(
                    &mut rt,
                    &mut scratch,
                    &mut gain.to(controls.volume()),
                    primed,
                    &mut late_wakeups,
                    controls,
                )?;
                if asked && wrote_packet {
                    primed = true;
                }
                Ok(())
            } else {
                stream.check()
            }
        };
        let lost = match step() {
            Ok(()) => {
                if wrote_packet {
                    buffer_errors = 0;
                }
                false
            }
            Err(e) if is_loss(&e) => true,
            Err(e) if e.code() == AUDCLNT_E_BUFFER_ERROR && buffer_errors < MAX_BUFFER_ERRORS => {
                buffer_errors += 1;
                log::warn!("WASAPI transient buffer error ({buffer_errors}/{MAX_BUFFER_ERRORS})");
                false
            }
            Err(e) => return Err(e.into()),
        };
        if controls.is_stopped() {
            break;
        }
        if late_wakeups != late_wakeups_seen {
            let delta = late_wakeups.wrapping_sub(late_wakeups_seen);
            late_wakeups_seen = late_wakeups;
            log::warn!(
                "lyra-audio: WASAPI exclusive recovered {delta} late wake-up(s) at {rate} Hz"
            );
        }
        if shared.report_progress(controls, &mut underruns_seen, rate) {
            last_progress = Instant::now();
        }
        if lost {
            log::warn!("the audio output {} went away", stream.name);
            devices::invalidate_cache();
            drop(rt);
            let rest = returned
                .take()
                .expect("dropping the state returns the audio");
            return Ok(Some((Some(stream.name), rest)));
        }
        // Follow the system's choice of output, off the audio-fill path, when the background
        // watcher reports a switch and neither pause-drain nor track-end drain is active.
        if !(playing && paused)
            && ended.is_none()
            && !shared.ended.load(Ordering::Acquire)
            && try_switch_default(
                &mut stream,
                &mut scratch,
                &mut playing,
                &mut primed,
                &mut asked,
                &mut last_switch_try,
            )
        {
            continue;
        }
        if output.bit_perfect && !playing && controls.is_paused() {
            drop(rt);
            let rest = returned
                .take()
                .expect("dropping the state returns the audio");
            return Ok(Some((None, rest)));
        }
        if shared.ended.load(Ordering::Acquire) {
            let ended = ended.get_or_insert_with(Instant::now);
            if !paused && ended.elapsed() >= stream.drain {
                break;
            }
        } else if playing && last_progress.elapsed() > TIMEOUT {
            return Err(Error::Output(format!(
                "no progress at {rate} Hz; check device availability and other streams"
            )));
        }
        let waiting = Instant::now();
        let timeout_ms = if waiting_for_prefill {
            5
        } else if playing {
            100
        } else {
            250
        };
        // The device wakes a playing stream each time it wants audio.
        let events = [stream.wants_audio.0, changed.0];
        // SAFETY: live events.
        let woken = unsafe { WaitForMultipleObjects(&events, false, timeout_ms) };
        if woken == WAIT_FAILED {
            return Err(windows::core::Error::from_thread().into());
        }
        asked = woken == WAIT_OBJECT_0;
        // The computer slept: the clock went on, but the device could not.
        if waiting.elapsed() > Duration::from_secs(1) {
            last_progress = Instant::now();
        }
    }
    // SAFETY: a live client.
    let _ = unsafe { stream.client.Stop() };
    let _ = unsafe { stream.client.Reset() };
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_formats_keep_source_precision() {
        assert_eq!(
            exclusive_formats(Some(16)).next(),
            Some((Samples::Short, 16))
        );
        assert_eq!(
            exclusive_formats(Some(24)).collect::<Vec<_>>(),
            [
                (Samples::Wide24, 24),
                (Samples::Packed, 24),
                (Samples::Wide, 32)
            ]
        );
        assert_eq!(
            exclusive_formats(Some(32)).collect::<Vec<_>>(),
            [(Samples::Wide, 32)]
        );
        assert!(exclusive_formats(None).any(|candidate| candidate == (Samples::Packed, 24)));
    }

    #[test]
    fn samples_keep_their_upper_bits() {
        let sample = 0x1234_5678_i32.to_le_bytes();
        let written = |s: Samples| {
            let mut out = vec![0xff; s.bytes()];
            s.write(&sample, &mut out);
            out
        };
        assert_eq!(written(Samples::Wide), [0x78, 0x56, 0x34, 0x12]);
        assert_eq!(written(Samples::Wide24), [0x00, 0x56, 0x34, 0x12]);
        assert_eq!(written(Samples::Packed), [0x56, 0x34, 0x12]);
        assert_eq!(written(Samples::Short), [0x34, 0x12]);
    }

    #[test]
    fn exclusive_periods_align_to_device_default_and_fall_back() {
        assert_eq!(
            exclusive_period_candidates(100_000, 30_000),
            vec![200_000, 100_000, 30_000]
        );
        assert_eq!(
            exclusive_period_candidates(120_000, 30_000),
            vec![240_000, 200_000, 120_000, 30_000]
        );
        assert_eq!(
            exclusive_period_candidates(101_587, 30_000),
            vec![203_174, 200_000, 101_587, 30_000]
        );
        assert_eq!(
            exclusive_period_candidates(50_000, 30_000),
            vec![200_000, 150_000, 100_000, 50_000, 30_000]
        );
        assert_eq!(
            exclusive_period_candidates(250_000, 30_000),
            vec![250_000, 200_000, 30_000]
        );
        assert_eq!(
            exclusive_period_candidates(10_000, 10_000),
            vec![200_000, 190_000, 180_000, 170_000, 10_000]
        );
        assert_eq!(frames_to_hns(448, 44_100, false), 101_587);
        assert_eq!(frames_to_hns(448, 44_100, true), 101_588);
    }

    #[test]
    fn full_volume_leaves_samples_untouched_and_a_change_ramps() {
        let samples: Vec<u8> = [i32::MAX, i32::MIN, 1000, -1000]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect();
        let mut gain = Gain(1.0);
        let mut same = samples.clone();
        gain.to(1.0).apply(&mut same, 2);
        assert_eq!(same, samples);

        let mut quieter = samples.clone();
        gain.to(0.0).apply(&mut quieter, 2);
        let first = i32::from_le_bytes(quieter[..4].try_into().unwrap());
        assert_eq!(first, i32::MAX / 2, "half way after one of two frames");
        assert_eq!(quieter[8..], [0; 8], "silent at the end");
        assert_eq!(gain.0, 0.0);
    }
}
