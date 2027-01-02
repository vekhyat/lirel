use crate::{
    Error, Loudness, LoudnessMatch, Result,
    eac3::{ChannelLayout, Eac3Decoder},
    resample::{MAX_OUTPUT_FRAMES, RateMatch},
};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration as Elapsed,
};
use symphonia::core::{
    codecs::audio::{
        AudioCodecParameters, AudioDecoder,
        well_known::{CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_MP3},
    },
    errors::{Error as SymphoniaError, SeekErrorKind},
    formats::{FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream, SeekBuffered},
    packet::Packet,
    units::{Duration, Time, TimeBase, Timestamp},
};
use symphonia::default::codecs::{AacDecoder, AlacDecoder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub codec: &'static str,
    pub rate: u32,
    pub channels: u8,
}

impl Format {
    /// Which of the song's mixes this is.
    pub fn mix(&self) -> Mix {
        match self.codec {
            "atmos" => Mix::Atmos,
            "dolby-audio" if self.channels > 2 => Mix::DolbyAudio,
            "dolby-audio" => Mix::DolbyAudioInStereo,
            "aac-binaural" | "binaural-aac" => Mix::Binaural,
            _ => Mix::Stereo,
        }
    }
}

/// The mixes of a song. Each has a level of its own, which can differ by many dB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mix {
    #[default]
    Stereo,
    Atmos,
    DolbyAudio,
    /// Dolby Audio mixed down to two channels, which lowers it so that it can't clip.
    DolbyAudioInStereo,
    /// Apple's pre-rendered binaural AAC-LC headphone mix, which has its own level
    /// separate from the plain stereo AAC mix.
    Binaural,
}

/// Compressed packets from outside a container file, e.g. a decrypted Apple Music stream.
pub trait PacketSource: Send {
    /// Next compressed packet (one ALAC frame / AAC access unit / mp4 sample). Ok(None) at end.
    fn next_packet(
        &mut self,
    ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>;

    /// PCM frames to drop from the start of the decoded output (AAC encoder
    /// delay or seek pre-roll). Read once, right after the first packet.
    fn discard_frames(&self) -> u64 {
        0
    }
}

enum Packets {
    File {
        reader: Box<dyn FormatReader>,
        track: u32,
        time_base: Option<TimeBase>,
    },
    Source(Box<dyn PacketSource>),
}

impl Packets {
    fn next(&mut self) -> Result<Option<Packet>> {
        match self {
            Packets::File { reader, track, .. } => {
                while let Some(packet) = reader.next_packet()? {
                    if packet.track_id == *track {
                        return Ok(Some(packet));
                    }
                }
                Ok(None)
            }
            // Neither codec needs packet timing: ALAC frames carry their length,
            // AAC-LC access units are 1024 frames.
            Packets::Source(source) => Ok(source
                .next_packet()
                .map_err(Error::Stream)?
                .map(|data| Packet::new(0, Timestamp::new(0), Duration::new(0), data))),
        }
    }
}

enum CodecBackend {
    Symphonia(Box<dyn AudioDecoder>),
    Eac3(Box<Eac3Decoder>),
}

pub struct Decoder {
    packets: Packets,
    decoder: CodecBackend,
    /// Format returned by [`Self::next_pcm`]. Its rate may be matched to the
    /// active output for a processed transition.
    format: Format,
    /// Native format of the underlying decoder.
    native_format: Format,
    /// Channel layout the current source renders to (Dolby mixes can share a mix and channel
    /// count while differing by downmix, binaural rendering or discrete surround).
    layout: ChannelLayout,
    exact_pcm: bool,
    samples: Vec<i32>,
    /// Streaming sample-rate match, present only when this track was matched
    /// to a different active output rate for a processed transition.
    matched: Option<RateMatch>,
    matched_mix: Mix,
    /// Frames still to drop; None until the source was asked after its first packet.
    discard: Option<u64>,
    /// Frames to drop on top of the source's own, once it is asked (a handoff's overlap).
    skip: u64,
    /// Frames until the end of the song. A file can have the encoder's padding after it.
    left: u64,
    /// Frames output at the current rate.
    frames: u64,
    /// Audio output before the current rate began.
    base: Elapsed,
    handoff: Option<Handoff>,
    damage: FileDamage,
    /// Set when it takes over in the middle of a song (see [`Self::with_loudness`]).
    pub(crate) loudness: Option<Loudness>,
    /// Fixed level match of this rendition when Sound Check is off.
    loudness_match: Option<LoudnessMatch>,
    /// Whether the current source carries Apple `iTunNORM` Sound Check metadata.
    has_sound_check: bool,
}

/// A decoded native chunk, before a sample-rate matched output stage.
struct NativeChunk {
    start: usize,
    end: usize,
    rate: u32,
    channels: u8,
    precision: Option<u16>,
    mix: Mix,
}

/// One block of decoded audio.
pub struct Block<'a> {
    /// The rate of these samples. It changes only when a [`Handoff`] brings a source at
    /// another rate.
    pub rate: u32,
    /// Number of interleaved channels per frame (2 for stereo, 6 for 5.1, 8 for 7.1).
    pub channels: u8,
    /// Valid PCM bits before samples are widened to the internal signed 32-bit format.
    pub(crate) precision: Option<u16>,
    /// Which of the song's mixes they come from.
    pub mix: Mix,
    /// The channel layout this mix is rendered to.
    pub layout: ChannelLayout,
    /// Whether these samples were resampled to another active output rate.
    pub rate_matched: bool,
    /// Whether this source carries Apple `iTunNORM` Sound Check metadata.
    pub has_sound_check: bool,
    pub(crate) loudness: Option<Loudness>,
    /// Fixed level match of this rendition when Sound Check is off.
    pub(crate) loudness_match: Option<LoudnessMatch>,
    /// Interleaved full-scale signed 32-bit PCM.
    pub samples: &'a [i32],
}

/// Lets another thread replace a playing decoder's source mid-track, e.g. to change
/// quality with the network. Times are decoder time: the audio this decoder has output,
/// from its first frame.
#[derive(Clone, Default)]
pub struct Handoff(Arc<HandoffShared>);

#[derive(Default)]
struct HandoffShared {
    /// Nanoseconds of audio output so far.
    decoded: AtomicU64,
    /// Fast lock-free check so `next_pcm` skips locking `next` when no offer is queued.
    has_offer: AtomicBool,
    next: Mutex<Option<(Decoder, Elapsed)>>,
    switches: AtomicU64,
}

impl Handoff {
    /// The audio the decoder has output so far. Playback trails it by what is buffered.
    pub fn decoded(&self) -> Elapsed {
        Elapsed::from_nanos(self.0.decoded.load(Ordering::Acquire))
    }

    /// Continues from `next` at the first block boundary at or after `starts_at`. `next`
    /// must begin exactly at `starts_at`; whatever the old source already output past that
    /// is decoded from `next` and dropped. It is also taken when the old source fails at or
    /// after `starts_at`, so cancelling a stalled source hands over at once. Replaces an
    /// offer not yet taken. A `next` at another sample rate reports a format change on the
    /// normal native path; a rate-matched transition keeps its active output rate and aligns
    /// the new source's fractional phase without a gap.
    pub fn offer(&self, next: Decoder, starts_at: Elapsed) {
        let mut slot = self.slot();
        *slot = Some((next, starts_at));
        self.0.has_offer.store(true, Ordering::Release);
    }

    /// Drops an offer not taken yet. Whether there was one.
    pub fn withdraw(&self) -> bool {
        let mut slot = self.slot();
        let had = slot.take().is_some();
        self.0.has_offer.store(false, Ordering::Release);
        had
    }

    /// Offers taken so far.
    pub fn switches(&self) -> u64 {
        self.0.switches.load(Ordering::Acquire)
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<(Decoder, Elapsed)>> {
        self.0.next.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Decoder {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_at(path, Elapsed::ZERO)
    }

    /// [`open`](Self::open), starting at `start`.
    pub fn open_at(path: impl AsRef<Path>, start: Elapsed) -> Result<Self> {
        let file = File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(Error::Source("expected a regular audio file"));
        }
        Self::media(Box::new(file), start, false)
    }

    /// Decodes an audio file in any supported container, from `start`.
    pub(crate) fn media(
        source: Box<dyn MediaSource>,
        start: Elapsed,
        remote: bool,
    ) -> Result<Self> {
        let mut input = MediaSourceStream::new(source, Default::default());
        // An AAC file starts and ends with silence from its encoder, and Symphonia plays that.
        let song = match lyra_stream::fmp4::read_info(&mut input) {
            Ok(info) if &info.codec == b"mp4a" => info.song_frames(),
            _ => 0..u64::MAX,
        };
        if input.seek_buffered(0) != 0 {
            input.seek(SeekFrom::Start(0))?;
        }
        let mut reader = symphonia::default::get_probe().probe(
            &Hint::new(),
            input,
            Default::default(),
            Default::default(),
        )?;
        let audio = reader
            .default_track(TrackType::Audio)
            .ok_or(Error::Source("no audio track"))?;
        let params = audio
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or(Error::Source("no audio codec"))?;
        let decoder =
            symphonia::default::get_codecs().make_audio_decoder(params, &Default::default())?;
        let track = audio.id;
        let time_base = audio.time_base;
        let rate = decoder.codec_params().sample_rate.unwrap_or_default();
        let mut skip = song.start;
        let mut left = song.end - song.start;
        if !start.is_zero() {
            // A nanosecond more, as the time of a frame is rounded down.
            let before = crate::frames_time(song.start, rate);
            let at = start + before + Elapsed::from_nanos(u64::from(song.start != 0));
            let time = i64::try_from(at.as_secs())
                .ok()
                .and_then(|secs| Time::try_new(secs, at.subsec_nanos()))
                .ok_or(Error::Source("invalid start position"))?;
            let target = || SeekTo::Time {
                time,
                track_id: Some(track),
            };
            // Exact seeking in a raw MP3 scans packets from the beginning.
            // Over the network, start at its estimated byte position when possible.
            let seeked = if remote && params.codec == CODEC_ID_MP3 {
                match reader.seek(SeekMode::Coarse, target()) {
                    Err(SymphoniaError::SeekError(
                        SeekErrorKind::Unseekable | SeekErrorKind::OutOfRange,
                    )) => reader.seek(SeekMode::Accurate, target()),
                    result => result,
                }
            } else {
                reader.seek(SeekMode::Accurate, target())
            }?;
            let frames = |units: i64| {
                time_base
                    .and_then(|base| base.calc_time(Timestamp::new(units.max(0))))
                    .and_then(|time| Elapsed::try_from_secs_f64(time.as_secs_f64()).ok())
                    .map_or(0, |time| time_to_frames(time, rate))
            };
            // A seek lands on the packet before `start`.
            skip = frames(seeked.required_ts.get() - seeked.actual_ts.get());
            if song.end != u64::MAX {
                // The very end still has a frame, as an empty track is an error.
                left = song
                    .end
                    .saturating_sub(frames(seeked.required_ts.get()))
                    .max(1);
            }
        }
        let mut decoder = Self::new(
            Packets::File {
                reader,
                track,
                time_base,
            },
            decoder,
        )?;
        decoder.skip = skip;
        decoder.left = left;
        Ok(decoder)
    }

    /// Decodes ALAC packets from `source`. `cookie` is the ALACSpecificConfig: the 24-byte
    /// magic cookie (48 with a channel layout), optionally still inside its 12-byte 'alac'
    /// box header, exactly as Symphonia's MP4 reader passes it as extra data.
    pub fn alac(cookie: &[u8], source: Box<dyn PacketSource>) -> Result<Self> {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_ALAC)
            .with_extra_data(cookie.into());
        Self::stereo_source(
            Box::new(AlacDecoder::try_new(&params, &Default::default())?),
            source,
        )
    }

    /// Decodes raw AAC-LC access units (no ADTS headers) from `source`. `asc` is
    /// the AudioSpecificConfig from the MP4 'esds' (Symphonia's extra data);
    /// it gives the rate and channels. HE-AAC is rejected. Output is the
    /// decoder's f32 converted to full-scale i32, clamped at ±1.0.
    pub fn aac(asc: &[u8], source: Box<dyn PacketSource>) -> Result<Self> {
        Self::aac_with_codec(asc, source, "aac")
    }

    /// Like [`Self::aac`], for Apple's pre-rendered binaural AAC-LC headphone
    /// mix. It reports [`Mix::Binaural`] so Sound Check keeps its own level
    /// apart from the plain stereo AAC mix.
    pub fn aac_binaural(asc: &[u8], source: Box<dyn PacketSource>) -> Result<Self> {
        Self::aac_with_codec(asc, source, "aac-binaural")
    }

    fn aac_with_codec(
        asc: &[u8],
        source: Box<dyn PacketSource>,
        codec: &'static str,
    ) -> Result<Self> {
        if asc.len() < 2 {
            return Err(Error::Source("AudioSpecificConfig shorter than 2 bytes"));
        }
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_AAC).with_extra_data(asc.into());
        let mut decoder = Self::stereo_source(
            Box::new(AacDecoder::try_new(&params, &Default::default())?),
            source,
        )?;
        decoder.format.codec = codec;
        decoder.native_format.codec = codec;
        decoder.matched_mix = decoder.native_format.mix();
        Ok(decoder)
    }

    fn stereo_source(
        decoder: Box<dyn AudioDecoder>,
        source: Box<dyn PacketSource>,
    ) -> Result<Self> {
        if decoder.codec_params().channels.as_ref().map(|c| c.count()) != Some(2) {
            return Err(Error::Source("expected stereo at a constant sample rate"));
        }
        Self::new(Packets::Source(source), decoder)
    }

    /// Decodes raw E-AC-3 / Dolby Atmos JOC access units from `source`. `dec3` is
    /// the MP4 'dec3' (`EC3SpecificBox`) payload (or empty for 48 kHz default).
    pub fn eac3(dec3: &[u8], layout: ChannelLayout, source: Box<dyn PacketSource>) -> Result<Self> {
        Ok(Self::dolby(
            "atmos",
            Eac3Decoder::new(dec3, layout)?,
            source,
            layout,
        ))
    }

    /// Decodes raw AC-3 syncframes (Apple's "Dolby Audio") from `source`. `dac3` is the MP4
    /// 'dac3' (`AC3SpecificBox`) payload.
    pub fn ac3(dac3: &[u8], layout: ChannelLayout, source: Box<dyn PacketSource>) -> Result<Self> {
        let ac3 = Eac3Decoder::new_ac3(dac3, layout)?;
        Ok(Self::dolby("dolby-audio", ac3, source, layout))
    }

    fn dolby(
        codec: &'static str,
        decoder: Eac3Decoder,
        source: Box<dyn PacketSource>,
        layout: ChannelLayout,
    ) -> Self {
        let format = Format {
            codec,
            rate: decoder.rate(),
            channels: decoder.channels(),
        };
        Self {
            packets: Packets::Source(source),
            decoder: CodecBackend::Eac3(Box::new(decoder)),
            format,
            native_format: format,
            layout,
            exact_pcm: false,
            samples: Vec::new(),
            matched: None,
            matched_mix: format.mix(),
            discard: None,
            skip: 0,
            left: u64::MAX,
            frames: 0,
            base: Elapsed::ZERO,
            handoff: None,
            damage: FileDamage::default(),
            loudness: None,
            loudness_match: None,
            has_sound_check: false,
        }
    }

    fn new(packets: Packets, decoder: Box<dyn AudioDecoder>) -> Result<Self> {
        // The ALAC cookie has the real rate, even when the MP4 sample entry
        // cannot represent rates above 65535 Hz.
        let rate = decoder
            .codec_params()
            .sample_rate
            .filter(|rate| (8000..=384000).contains(rate))
            .ok_or(Error::Source("unknown or unsupported sample rate"))?;
        let format = Format {
            codec: decoder.codec_info().short_name,
            rate,
            channels: 2,
        };
        Ok(Self {
            packets,
            decoder: CodecBackend::Symphonia(decoder),
            format,
            native_format: format,
            layout: ChannelLayout::Stereo,
            exact_pcm: false,
            samples: Vec::new(),
            matched: None,
            matched_mix: format.mix(),
            discard: None,
            skip: 0,
            left: u64::MAX,
            frames: 0,
            base: Elapsed::ZERO,
            handoff: None,
            damage: FileDamage::default(),
            loudness: None,
            loudness_match: None,
            has_sound_check: false,
        })
    }

    /// Says how loud this mix of the song is, before it is offered to a [`Handoff`].
    pub fn with_loudness(self, loudness: Option<Loudness>) -> Self {
        Self { loudness, ..self }
    }

    /// Sets the fixed level match of this rendition when Sound Check is off.
    pub fn set_loudness_match(&mut self, loudness_match: Option<LoudnessMatch>) {
        self.loudness_match = loudness_match;
    }

    /// Builder form of [`Self::set_loudness_match`].
    pub fn with_loudness_match(self, loudness_match: Option<LoudnessMatch>) -> Self {
        Self {
            loudness_match,
            ..self
        }
    }

    /// The fixed level match of the current rendition when Sound Check is off.
    pub fn loudness_match(&self) -> Option<LoudnessMatch> {
        self.loudness_match
    }

    /// Marks whether this source carries Apple `iTunNORM` Sound Check metadata.
    pub fn set_sound_check(&mut self, has_sound_check: bool) {
        self.has_sound_check = has_sound_check;
    }

    /// Builder form of [`Self::set_sound_check`].
    pub fn with_sound_check(mut self, has_sound_check: bool) -> Self {
        self.has_sound_check = has_sound_check;
        self
    }

    /// Whether the current source carries Apple `iTunNORM` Sound Check metadata.
    pub fn has_sound_check(&self) -> bool {
        self.has_sound_check
    }

    /// The format of the source playing now (see [`Handoff`]).
    pub fn format(&self) -> Format {
        self.format
    }

    /// The channel layout the current source renders to.
    pub fn layout(&self) -> ChannelLayout {
        self.layout
    }

    /// Whether this decoder currently resamples its source to the active output rate.
    pub(crate) fn rate_matched(&self) -> bool {
        self.matched.is_some()
    }

    /// ALAC's source precision, from the magic cookie accepted by the decoder.
    pub fn alac_bit_depth(&self) -> Option<u32> {
        let CodecBackend::Symphonia(decoder) = &self.decoder else {
            return None;
        };
        let params = decoder.codec_params();
        if params.codec != CODEC_ID_ALAC {
            return None;
        }
        let mut cookie = params.extra_data.as_deref()?;
        for header in [b"frma", b"alac"] {
            if cookie.get(4..8) == Some(header) {
                cookie = cookie.get(12..)?;
            }
        }
        cookie.get(5).copied().map(u32::from)
    }

    pub(crate) fn pcm_precision(&self) -> Option<u16> {
        if self.matched.is_some() {
            return None;
        }
        self.native_precision()
    }

    fn native_precision(&self) -> Option<u16> {
        let CodecBackend::Symphonia(decoder) = &self.decoder else {
            return None;
        };
        let params = decoder.codec_params();
        let lossless = params.codec == CODEC_ID_ALAC
            || self.native_format.codec == "flac"
            || self.native_format.codec.starts_with("pcm");
        // Floating-point samples have no integer precision to keep.
        if !lossless || self.native_format.codec.starts_with("pcm_f") {
            return None;
        }
        Some(
            self.alac_bit_depth()
                .or(params.bits_per_sample)
                .filter(|bits| (1..=32).contains(bits))
                .unwrap_or(32) as u16,
        )
    }

    /// Presents this decoder at `rate` when it is being used as the incoming
    /// track of a processed transition. Same-rate sources are returned untouched;
    /// no channel remapping is performed.
    pub(crate) fn matched_rate(&mut self, rate: u32) -> Result<()> {
        if rate == self.format.rate
            && self
                .matched
                .as_ref()
                .is_none_or(|stage| stage.target_rate() == rate)
        {
            return Ok(());
        }
        if self.frames != 0 || self.base != Elapsed::ZERO {
            return Err(Error::Source(
                "cannot change output rate after decoding began",
            ));
        }
        let channels = self.native_format.channels;
        if let Some(stage) = self.matched.as_mut()
            && stage.target_rate() == rate
            && stage.source_rate() == self.native_format.rate
        {
            return Ok(());
        }
        self.matched = Some(RateMatch::new(
            self.native_format.rate,
            rate,
            usize::from(channels),
        )?);
        self.matched_mix = self.native_format.mix();
        self.format.rate = rate;
        self.format.channels = channels;
        Ok(())
    }

    pub(crate) fn preserve_pcm(&mut self) {
        if self.matched.is_none() {
            self.exact_pcm = true;
        }
    }

    /// The handle to swap this decoder's source from another thread.
    pub fn handoff(&mut self) -> Handoff {
        self.handoff.get_or_insert_with(Handoff::default).clone()
    }

    /// The audio output so far.
    pub fn decoded(&self) -> Elapsed {
        self.base + crate::frames_time(self.frames, self.format.rate)
    }

    /// Takes a [`Handoff`] offer due at the decoded position. Whether it did.
    fn take_handoff(&mut self) -> bool {
        let Some(handoff) = &self.handoff else {
            return false;
        };
        if !handoff.0.has_offer.load(Ordering::Acquire) {
            return false;
        }
        let decoded = self.decoded();
        let (mut next, starts_at) = {
            let mut slot = handoff.slot();
            if !matches!(&*slot, Some((_, at)) if *at <= decoded) {
                return false;
            }
            let Some(offer) = slot.take() else {
                return false;
            };
            handoff.0.has_offer.store(false, Ordering::Release);
            offer
        };
        if self.exact_pcm {
            next.preserve_pcm();
        }
        let handoff = handoff.clone();
        let next_native = next.native_format;
        let next_channels = usize::from(next_native.channels);
        let mut keep_matched = false;
        if let Some(stage) = self.matched.as_mut() {
            if next_channels != stage.channels() {
                // Preserve the offer so the normal native format-change path
                // can reopen the output instead of dropping the replacement.
                log::warn!(
                    "lyra-audio: handoff changes channel layout; switching to native format"
                );
            } else if next_native.rate == stage.target_rate() {
                // The replacement already produces the active output rate, so keep
                // its PCM untouched instead of passing it through the resampler.
                log::debug!(
                    "lyra-audio: handoff source is already at active output rate; dropping rate match"
                );
            } else {
                let half = if next_native.rate == stage.source_rate() {
                    stage.half_taps()
                } else {
                    crate::resample::half_taps_for(next_native.rate, stage.target_rate())
                };
                let (skip, phase) = handoff_phase(
                    self.frames,
                    self.format.rate,
                    starts_at,
                    next_native.rate,
                    half,
                );
                match stage.restart(next_native.rate, next_channels, phase) {
                    Ok(()) => {
                        keep_matched = true;
                        self.skip = skip;
                    }
                    Err(e) => log::warn!(
                        "lyra-audio: handoff cannot be rate matched ({e}); switching to native format"
                    ),
                }
            }
        }
        if keep_matched {
            self.native_format = next_native;
            self.format.codec = next_native.codec;
            self.format.channels = next_native.channels;
            self.matched_mix = next_native.mix();
        } else {
            // Normal native handoff: a channel or rate change leaves the matched
            // stage and is reported by the next decoded block.
            self.matched = None;
            let rate = next_native.rate;
            if rate != self.format.rate {
                self.base = decoded;
                self.frames = 0;
            }
            self.format = next_native;
            self.native_format = next_native;
            self.matched_mix = next_native.mix();
            self.skip = time_to_frames(decoded - starts_at, rate);
        }
        self.layout = next.layout;
        // Drops the old source (and its download) here, on the decoding thread.
        self.packets = next.packets;
        self.decoder = next.decoder;
        self.damage = next.damage;
        self.loudness = next.loudness;
        self.loudness_match = next.loudness_match;
        self.has_sound_check = next.has_sound_check;
        self.discard = None;
        self.left = next.left;
        handoff.0.switches.fetch_add(1, Ordering::AcqRel);
        log::info!(
            "lyra-audio: switched source to {} at {:.1} s",
            self.format.codec,
            decoded.as_secs_f64()
        );
        true
    }

    /// Interleaved stereo, full-scale signed 32-bit PCM. Integer ALAC never
    /// passes through a float mixer here; AAC's f32 is scaled by 2^31 and
    /// clamped (Symphonia's f32 → i32 conversion). Reject layout changes
    /// instead of remixing.
    pub fn next_block(&mut self) -> Result<Option<&[i32]>> {
        Ok(self.next_pcm()?.map(|block| block.samples))
    }

    /// [`next_block`](Self::next_block) with the block's rate and channel count, which a [`Handoff`] can change.
    pub fn next_pcm(&mut self) -> Result<Option<Block<'_>>> {
        if self.matched.is_some() {
            self.next_pcm_matched()
        } else {
            self.next_pcm_native()
        }
    }

    fn publish_decoded(&self) {
        if let Some(handoff) = &self.handoff {
            let nanos = u64::try_from(self.decoded().as_nanos()).unwrap_or(u64::MAX);
            handoff.0.decoded.store(nanos, Ordering::Release);
        }
    }

    fn next_pcm_native(&mut self) -> Result<Option<Block<'_>>> {
        let Some(chunk) = self.next_native_chunk()? else {
            return Ok(None);
        };
        let frames = (chunk.end - chunk.start) / usize::from(chunk.channels);
        self.frames += frames as u64;
        self.publish_decoded();
        Ok(Some(Block {
            rate: chunk.rate,
            channels: chunk.channels,
            precision: chunk.precision,
            mix: chunk.mix,
            layout: self.layout,
            rate_matched: false,
            has_sound_check: self.has_sound_check,
            loudness: self.loudness,
            loudness_match: self.loudness_match,
            samples: &self.samples[chunk.start..chunk.end],
        }))
    }

    fn next_pcm_matched(&mut self) -> Result<Option<Block<'_>>> {
        loop {
            let made = self
                .matched
                .as_mut()
                .map_or(0, |stage| stage.produce(MAX_OUTPUT_FRAMES));
            if made > 0 {
                self.frames += made as u64;
                self.publish_decoded();
                let rate = self.format.rate;
                let channels = self.format.channels;
                let mix = self.matched_mix;
                let loudness = self.loudness;
                let Some(stage) = self.matched.as_ref() else {
                    return Ok(None);
                };
                let layout = self.layout;
                let has_sound_check = self.has_sound_check;
                let loudness_match = self.loudness_match;
                return Ok(Some(Block {
                    rate,
                    channels,
                    precision: None,
                    mix,
                    layout,
                    rate_matched: true,
                    has_sound_check,
                    loudness,
                    loudness_match,
                    samples: stage.output(),
                }));
            }
            let finished = self.matched.as_ref().is_some_and(RateMatch::is_finished);
            if finished {
                self.publish_decoded();
                return Ok(None);
            }
            let input_eof = self.matched.as_ref().is_some_and(RateMatch::input_eof);
            if input_eof {
                // No output could be produced and the input is over: there is
                // nothing left to drain (guards against a zero-length tail).
                return Ok(None);
            }
            match self.next_native_chunk()? {
                Some(chunk) => {
                    // A channel-changing handoff leaves matched mode and
                    // propagates the replacement as a normal native block.
                    if self.matched.is_none() {
                        let channels = usize::from(chunk.channels);
                        let frames = (chunk.end - chunk.start) / channels;
                        self.frames += frames as u64;
                        self.publish_decoded();
                        return Ok(Some(Block {
                            rate: chunk.rate,
                            channels: chunk.channels,
                            precision: chunk.precision,
                            mix: chunk.mix,
                            layout: self.layout,
                            rate_matched: false,
                            has_sound_check: self.has_sound_check,
                            loudness: self.loudness,
                            loudness_match: self.loudness_match,
                            samples: &self.samples[chunk.start..chunk.end],
                        }));
                    }
                    let channels = usize::from(chunk.channels);
                    let (source_rate, stage_channels) = {
                        let stage = self.matched.as_ref().expect("checked above");
                        (stage.source_rate(), stage.channels())
                    };
                    if channels != stage_channels {
                        return Err(Error::Source(
                            "channel layout changed during transition conversion",
                        ));
                    }
                    if chunk.rate != source_rate {
                        self.matched
                            .as_mut()
                            .expect("checked above")
                            .restart(chunk.rate, channels, 0.0)?;
                    }
                    self.matched_mix = chunk.mix;
                    let samples = &self.samples[chunk.start..chunk.end];
                    self.matched.as_mut().expect("checked above").push(samples);
                }
                None => {
                    self.matched.as_mut().expect("checked above").mark_eof();
                }
            }
        }
    }

    fn next_native_chunk(&mut self) -> Result<Option<NativeChunk>> {
        loop {
            self.take_handoff();
            if self.left == 0 {
                self.damage.check_eof()?;
                return Ok(None);
            }
            let packet = match self.packets.next() {
                Ok(Some(packet)) => Some(packet),
                Ok(None) => None,
                // The source failed, maybe cancelled for the offer waiting to replace it.
                Err(e) => {
                    if self.take_handoff() {
                        continue;
                    }
                    return Err(e);
                }
            };
            let frames = match packet {
                None => {
                    self.damage.check_eof()?;
                    let CodecBackend::Eac3(eac3) = &mut self.decoder else {
                        return Ok(None);
                    };
                    let drained = eac3.drain(&mut self.samples)?;
                    if drained == 0 {
                        return Ok(None);
                    }
                    drained
                }
                Some(packet) => {
                    if self.discard.is_none() {
                        let own = match &self.packets {
                            Packets::Source(source) => source.discard_frames(),
                            Packets::File { .. } => 0,
                        };
                        self.discard = Some(own.saturating_add(std::mem::take(&mut self.skip)));
                    }
                    match &mut self.decoder {
                        CodecBackend::Eac3(eac3) => {
                            let frames = eac3.decode(&packet.data, &mut self.samples)?;
                            if frames == 0 {
                                continue;
                            }
                            frames
                        }
                        CodecBackend::Symphonia(decoder) => {
                            let is_file = matches!(self.packets, Packets::File { .. });
                            let decoded = decoder.decode(&packet).and_then(|buf| {
                                if is_file && buf.frames() == 0 && packet.dur.get() != 0 {
                                    return Err(SymphoniaError::DecodeError("empty audio packet"));
                                }
                                Ok(buf)
                            });
                            match decoded {
                                Ok(buf) => {
                                    let channels = buf.spec().channels().count();
                                    let mono = channels == 1 && is_file;
                                    if buf.spec().rate() != self.native_format.rate
                                        || (channels != usize::from(self.native_format.channels)
                                            && !mono)
                                    {
                                        return Err(Error::Source(
                                            "expected stereo at a constant sample rate",
                                        ));
                                    }
                                    let frames = buf.frames();
                                    self.damage.decoded(frames);
                                    self.samples.resize(buf.samples_interleaved(), 0);
                                    buf.copy_to_slice_interleaved(&mut self.samples);
                                    if mono {
                                        stereo_from_mono(&mut self.samples);
                                    }
                                    frames
                                }
                                Err(e)
                                    if !self.exact_pcm
                                        && let Packets::File { time_base, .. } = self.packets
                                        && damaged_packet(&e) =>
                                {
                                    let frames = self.damage.silence(
                                        packet.dur,
                                        time_base,
                                        self.native_format.rate,
                                    )?;
                                    log::debug!(
                                        "concealing a damaged packet with {frames} silent frames: {e}"
                                    );
                                    self.samples.clear();
                                    self.samples.resize(frames * 2, 0);
                                    frames
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                    }
                }
            };
            let channels = usize::from(self.native_format.channels);
            let drop = self.discard.unwrap_or(0).min(frames as u64) as usize;
            self.discard = self.discard.map(|d| d - drop as u64);
            if frames == drop {
                continue;
            }
            let end = drop + (frames - drop).min(usize::try_from(self.left).unwrap_or(usize::MAX));
            self.left -= (end - drop) as u64;
            return Ok(Some(NativeChunk {
                start: drop * channels,
                end: end * channels,
                rate: self.native_format.rate,
                channels: self.native_format.channels,
                precision: self.native_precision(),
                mix: self.native_format.mix(),
            }));
        }
    }
}

fn damaged_packet(error: &SymphoniaError) -> bool {
    matches!(error, SymphoniaError::DecodeError(_))
        || matches!(error, SymphoniaError::IoError(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
}

fn stereo_from_mono(samples: &mut Vec<i32>) {
    let frames = samples.len();
    samples.resize(frames * 2, 0);
    for at in (0..frames).rev() {
        let sample = samples[at];
        samples[at * 2] = sample;
        samples[at * 2 + 1] = sample;
    }
}

// Eight consecutive packets cover roughly 0.2 s of AAC/MP3 or 0.74 s of
// typical CD-rate ALAC. Conceal isolated damage and fail on sustained corruption.
const MAX_DAMAGED_PACKETS: u8 = 8;

#[derive(Default)]
struct FileDamage {
    consecutive: u8,
    decoded_audio: bool,
}

impl FileDamage {
    fn decoded(&mut self, frames: usize) {
        if frames > 0 {
            self.consecutive = 0;
            self.decoded_audio = true;
        }
    }

    fn check_eof(&self) -> Result<()> {
        if self.consecutive != 0 && !self.decoded_audio {
            return Err(SymphoniaError::DecodeError("audio file has no decodable packets").into());
        }
        Ok(())
    }

    fn silence(
        &mut self,
        duration: Duration,
        time_base: Option<TimeBase>,
        rate: u32,
    ) -> Result<usize> {
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive >= MAX_DAMAGED_PACKETS {
            return Err(
                SymphoniaError::DecodeError("too many damaged audio packets in a row").into(),
            );
        }
        // Packet duration excludes any trim, and uses container timebase units.
        let base = time_base.ok_or(SymphoniaError::DecodeError(
            "damaged packet has no timebase",
        ))?;
        let samples = u128::from(duration.get()) * u128::from(base.numer.get()) * u128::from(rate);
        let scale = u128::from(base.denom.get());
        let frames = (samples + scale / 2) / scale;
        // Fits any supported ALAC frame, while bounding allocations from corrupt metadata.
        if frames > u128::from(rate) * 10 {
            return Err(SymphoniaError::DecodeError("invalid damaged packet duration").into());
        }
        Ok(frames as usize)
    }
}

fn time_to_frames(time: Elapsed, rate: u32) -> u64 {
    // Nearest frame: `decoded` was floored to whole nanoseconds.
    let frames = (time.as_nanos() * u128::from(rate) + 500_000_000) / 1_000_000_000;
    u64::try_from(frames).unwrap_or(u64::MAX)
}

/// Integer native frames to drop and fractional phase for replacing a source
/// inside a rate-matched decoder. Keeping `half - 1` pre-roll frames lets the
/// new source fill the filter history before the first output at the current
/// output frame. The phase is computed from exact output-frame time, not a
/// rounded native-frame count, so repeated handoffs do not drift.
fn handoff_phase(
    output_frames: u64,
    target_rate: u32,
    starts_at: Elapsed,
    source_rate: u32,
    half: u64,
) -> (u64, f64) {
    let target = u128::from(target_rate.max(1));
    let source = u128::from(source_rate);
    let decoded_ns = u128::from(output_frames) * 1_000_000_000;
    let start_ns = starts_at.as_nanos() * target;
    let elapsed_ns = decoded_ns.saturating_sub(start_ns);
    let denominator = target * 1_000_000_000;
    let numerator = elapsed_ns.saturating_mul(source);
    let integral = numerator / denominator;
    let fractional = (numerator % denominator) as f64 / denominator as f64;
    let preroll = half.saturating_sub(1);
    if integral >= u128::from(preroll) {
        let skip = integral - u128::from(preroll);
        let skip = u64::try_from(skip).unwrap_or(u64::MAX);
        (skip, preroll as f64 + fractional)
    } else {
        let integral = u64::try_from(integral).unwrap_or(u64::MAX);
        (0, integral as f64 + fractional)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const FILE: &[u8] = include_bytes!("../tests/fixtures/44100-16.m4a");

    fn file_decoder(bytes: Vec<u8>) -> Decoder {
        Decoder::media(Box::new(Cursor::new(bytes)), Elapsed::ZERO, false).unwrap()
    }

    fn corrupt_alac_packets(count: usize) -> Vec<u8> {
        let mut bytes = FILE.to_vec();
        let index = |name: &[u8]| FILE.windows(4).position(|window| window == name).unwrap();
        let mut packet = index(b"mdat") + 4;
        let sizes = index(b"stsz") + 16;
        for size in FILE[sizes..].as_chunks::<4>().0.iter().take(count) {
            // Set the ALAC element tag to the unsupported CCE tag.
            bytes[packet] = 0b0100_0000;
            packet += u32::from_be_bytes(*size) as usize;
        }
        bytes
    }

    #[test]
    fn damaged_file_packet_emits_silence_and_keeps_its_place() {
        let mut original = file_decoder(FILE.to_vec());
        let count = original.next_block().unwrap().unwrap().len();
        let mut damaged = file_decoder(corrupt_alac_packets(1));
        let samples = damaged.next_block().unwrap().unwrap();
        assert_eq!(samples.len(), count);
        assert!(samples.iter().all(|&sample| sample == 0));
        assert_eq!(damaged.decoded(), original.decoded());
        assert_eq!(
            damaged.next_block().unwrap(),
            original.next_block().unwrap()
        );
        assert!(damaged.next_block().unwrap().is_none());
    }

    #[test]
    fn a_short_fully_corrupt_file_fails_instead_of_ending() {
        let mut damaged = file_decoder(corrupt_alac_packets(2));
        for _ in 0..2 {
            assert!(damaged.next_block().unwrap().is_some());
        }
        assert!(
            damaged
                .next_block()
                .unwrap_err()
                .to_string()
                .contains("no decodable packets")
        );
    }

    #[test]
    fn eight_consecutive_failures_are_fatal_and_a_good_packet_resets_the_count() {
        let mut damage = FileDamage::default();
        let base = TimeBase::try_new(1, 1000);
        for _ in 1..MAX_DAMAGED_PACKETS {
            assert_eq!(
                damage.silence(Duration::new(25), base, 48_000).unwrap(),
                1200
            );
        }
        damage.decoded(1);
        for _ in 1..MAX_DAMAGED_PACKETS {
            assert!(damage.silence(Duration::new(25), base, 48_000).is_ok());
        }
        assert!(damage.silence(Duration::new(25), base, 48_000).is_err());
    }

    const EAC3_51: &[u8] = include_bytes!("../tests/fixtures/eac3-51-48000.eac3");

    struct Eac3Packets(std::slice::Chunks<'static, u8>);

    impl PacketSource for Eac3Packets {
        fn next_packet(
            &mut self,
        ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>
        {
            Ok(self.0.next().map(<[u8]>::to_vec))
        }
    }

    fn eac3_51_decoder() -> Decoder {
        Decoder::eac3(
            &[0x0e, 0x00, 0x20, 0x0f, 0x00],
            crate::ChannelLayout::Surround51,
            Box::new(Eac3Packets(EAC3_51.chunks(EAC3_51.len() / 16))),
        )
        .unwrap()
    }

    fn wav_decoder(rate: u32, pcm: &[i32]) -> Decoder {
        let bytes = crate::mixer::tests::wav_32bit_stereo(rate, pcm);
        Decoder::media(Box::new(Cursor::new(bytes)), Elapsed::ZERO, false).unwrap()
    }

    fn sine_pcm(rate: u32, frames: usize) -> Vec<i32> {
        (0..frames)
            .flat_map(|i| {
                let t = i as f64 / f64::from(rate);
                let x = (std::f64::consts::TAU * 1_000.0 * t).sin() * 0.3
                    + (std::f64::consts::TAU * 1_700.0 * t).sin() * 0.1;
                let sample = (x * 2_147_483_648.0) as i32;
                [sample, sample]
            })
            .collect()
    }

    #[test]
    fn matched_handoff_channel_change_propagates_native_format() {
        let pcm = sine_pcm(96_000, 48_000);
        let mut decoder = wav_decoder(96_000, &pcm);
        decoder.matched_rate(44_100).unwrap();
        let handoff = decoder.handoff();
        let first = decoder.next_pcm().unwrap().unwrap();
        assert_eq!((first.rate, first.channels), (44_100, 2));
        handoff.offer(eac3_51_decoder(), Elapsed::ZERO);
        let mut switched = false;
        while let Some(block) = decoder.next_pcm().unwrap() {
            if block.rate == 48_000 {
                assert_eq!(block.channels, 6);
                switched = true;
                break;
            }
            assert_eq!((block.rate, block.channels), (44_100, 2));
        }
        assert!(switched, "channel-changing offer was not accepted");
        assert_eq!(handoff.switches(), 1);
        assert_eq!(decoder.format().rate, 48_000);
        assert_eq!(decoder.format().channels, 6);
        let next = decoder.next_pcm().unwrap().unwrap();
        assert_eq!((next.rate, next.channels), (48_000, 6));
    }

    #[test]
    fn matched_handoff_channel_change_recovers_a_stalled_source() {
        struct Failing;
        impl PacketSource for Failing {
            fn next_packet(
                &mut self,
            ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>
            {
                Err(Error::Stream("stalled source".into()).into())
            }
        }
        let mut decoder = Decoder::aac(&[0x12, 0x10], Box::new(Failing)).unwrap();
        decoder.matched_rate(48_000).unwrap();
        let handoff = decoder.handoff();
        handoff.offer(eac3_51_decoder(), Elapsed::ZERO);
        let block = decoder.next_pcm().unwrap().unwrap();
        assert_eq!((block.rate, block.channels), (48_000, 6));
        assert_eq!(handoff.switches(), 1);
    }

    #[test]
    fn matched_handoff_phase_uses_exact_fractional_position() {
        let half = crate::resample::half_taps_for(96_000, 44_100);
        let (skip, phase) = handoff_phase(4_096, 44_100, Elapsed::ZERO, 96_000, half);
        let expected: f64 = 4_096.0 * 96_000.0 / 44_100.0;
        let preroll = half - 1;
        assert_eq!(skip, expected.floor() as u64 - preroll);
        assert!(
            (phase - (preroll as f64 + expected.fract())).abs() < 1e-9,
            "phase {phase}, expected {}",
            preroll as f64 + expected.fract()
        );
    }

    #[test]
    fn matched_mid_track_handoff_keeps_history_and_phase() {
        const RATE: u32 = 96_000;
        const TARGET: u32 = 44_100;
        let pcm = sine_pcm(RATE, RATE as usize);
        let mut reference = wav_decoder(RATE, &pcm);
        reference.matched_rate(TARGET).unwrap();
        let mut expected = Vec::new();
        while let Some(block) = reference.next_pcm().unwrap() {
            expected.extend_from_slice(block.samples);
        }

        let mut decoder = wav_decoder(RATE, &pcm);
        decoder.matched_rate(TARGET).unwrap();
        let handoff = decoder.handoff();
        let first = decoder.next_pcm().unwrap().unwrap().samples.to_vec();
        handoff.offer(wav_decoder(RATE, &pcm), Elapsed::ZERO);
        let mut actual = first;
        while let Some(block) = decoder.next_pcm().unwrap() {
            actual.extend_from_slice(block.samples);
        }
        assert_eq!(handoff.switches(), 1);
        assert_eq!(actual.len(), expected.len());
        let max_diff = actual
            .iter()
            .zip(&expected)
            .map(|(&a, &b)| (i64::from(a) - i64::from(b)).abs())
            .max()
            .unwrap();
        assert!(
            max_diff <= 16,
            "matched handoff broke continuity: max sample difference {max_diff}"
        );
    }

    #[test]
    fn matched_handoff_to_native_target_rate_drops_resampling_exactly() {
        const SOURCE_RATE: u32 = 96_000;
        const TARGET_RATE: u32 = 48_000;
        let source_pcm = sine_pcm(SOURCE_RATE, SOURCE_RATE as usize);
        let target_pcm: Vec<i32> = (0..TARGET_RATE as usize)
            .flat_map(|i| {
                let s = ((i as i64 * 7_919) % 200_001 - 100_000) as i32;
                [s, -s]
            })
            .collect();
        let mut decoder = wav_decoder(SOURCE_RATE, &source_pcm);
        decoder.matched_rate(TARGET_RATE).unwrap();
        let handoff = decoder.handoff();
        handoff.offer(wav_decoder(TARGET_RATE, &target_pcm), Elapsed::ZERO);
        let mut output = Vec::new();
        while let Some(block) = decoder.next_pcm().unwrap() {
            assert_eq!(block.rate, TARGET_RATE);
            output.extend_from_slice(block.samples);
        }
        assert_eq!(handoff.switches(), 1);
        assert_eq!(decoder.format().rate, TARGET_RATE);
        assert_eq!(output, target_pcm);
    }

    #[test]
    fn a_same_mix_handoff_reports_the_replacement_loudness_metadata() {
        const RATE: u32 = 48_000;
        let pcm = sine_pcm(RATE, RATE as usize);
        let old = Loudness {
            integrated_lufs: -18.0,
            peak: None,
        };
        let new = Loudness {
            integrated_lufs: -10.0,
            peak: None,
        };
        let old_match = LoudnessMatch { gain_db: 3.0 };
        let new_match = LoudnessMatch { gain_db: -3.0 };
        let mut decoder = wav_decoder(RATE, &pcm)
            .with_loudness(Some(old))
            .with_loudness_match(Some(old_match));
        let handoff = decoder.handoff();
        let (first_mix, first_layout) = {
            let first = decoder.next_pcm().unwrap().unwrap();
            assert_eq!(first.mix, Mix::Stereo);
            assert_eq!(first.layout, ChannelLayout::Stereo);
            assert_eq!(first.loudness, Some(old));
            assert_eq!(first.loudness_match, Some(old_match));
            (first.mix, first.layout)
        };
        let replacement = wav_decoder(RATE, &pcm)
            .with_loudness(Some(new))
            .with_loudness_match(Some(new_match));
        handoff.offer(replacement, Elapsed::ZERO);
        let block = decoder.next_pcm().unwrap().unwrap();
        assert_eq!(block.mix, first_mix);
        assert_eq!(block.layout, first_layout);
        assert_eq!(block.loudness, Some(new));
        assert_eq!(block.loudness_match, Some(new_match));
        assert_eq!(handoff.switches(), 1);
    }

    #[test]
    fn stream_errors_do_not_turn_into_silence() {
        struct FailingStream;

        impl PacketSource for FailingStream {
            fn next_packet(
                &mut self,
            ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>
            {
                Err(lyra_stream::Error::Decrypt("test key rejected".into()).into())
            }
        }

        let mut decoder = Decoder::aac(&[0x12, 0x10], Box::new(FailingStream)).unwrap();
        let Err(Error::Stream(error)) = decoder.next_block() else {
            panic!("stream error was replaced");
        };
        assert!(matches!(
            error.downcast_ref::<lyra_stream::Error>(),
            Some(lyra_stream::Error::Decrypt(message)) if message == "test key rejected"
        ));
    }
}
