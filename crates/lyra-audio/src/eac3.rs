//! Pure-Rust Dolby Atmos (E-AC-3 JOC) and Dolby Digital Plus (E-AC-3) decoder.
//!
//! Uses `openjoc-api` to decode E-AC-3 JOC object streams into stereo,
//! virtual 7.1.4 binaural HRTF (for headphones), or discrete 5.1 / 7.1
//! surround PCM. Streams without JOC metadata (plain Dolby Digital Plus
//! 5.1 / stereo) fall back seamlessly to `openjoc-eac3`'s ETSI TS 102 366
//! base decoder with overload-protected stereo downmix or direct surround
//! channel mapping. So does AC-3, which Apple calls Dolby Audio.

use crate::{DeviceKind, Error, Result};
use lyra_core::SpatialMode;
use openjoc_api::{
    BinauralConfig, BinauralLfePolicy, DialnormMode, DownmixPolicy, DrcPolicy, OpenJocConfig,
    OpenJocPacket, OpenJocSession, RenderMode, ValidationProfile,
};
use openjoc_eac3::{
    AudioPcmSynthesizer, ChannelLocation, DownmixMetadata, DynamicRangeControl, InternalBasePolicy,
    JocAccessUnitPcmDecoder, StereoDownmixMode, decode_audio_frame_pcm_with_policy,
    group_access_units, index_syncframes, inspect_channel_locations, parse_bsi,
    parse_joc_access_unit, stereo_downmix_matrix,
};

/// Compact 11-direction 7.1.4 virtual-speaker HRIR subset extracted from the
/// SADIE II D1 (Neumann KU100) 48 kHz 256-tap dataset (University of York
/// Audio Lab, DOI 10.5281/zenodo.10886409, Apache-2.0). Produces bit-exact
/// identical output to OpenJOC's full built-in KU100 HRTF in 24 KB.
const SADIE_KU100_714_SOFA: &[u8] = include_bytes!("../assets/sadie-ii-d1-ku100-714.sofa");

/// Transparent -1.5 dB headroom trim for binaural output (`openjoc-api` disables
/// its final linked limiter in binaural mode). Prevents occasional chorus peaks
/// from clipping above 0 dBFS and matches loudness to stereo Atmos within 0.3 dB.
const BINAURAL_HEADROOM_GAIN: f32 = 0.8414;

/// Output channel layout requested from the E-AC-3 / Atmos decoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChannelLayout {
    /// 2.0 stereo downmix (`FL, FR`).
    #[default]
    Stereo,
    /// Virtual 7.1.4 Atmos rendered via binaural HRTF to 2-channel headphones (`L, R`).
    Binaural,
    /// 5.1 surround (`FL, FR, FC, LFE, Ls, Rs`).
    Surround51,
    /// 7.1 surround (`FL, FR, FC, LFE, Lb, Rb, Ls, Rs`).
    Surround71,
}

impl ChannelLayout {
    /// Number of interleaved PCM channels produced for this layout.
    pub const fn channels(self) -> u8 {
        match self {
            Self::Stereo | Self::Binaural => 2,
            Self::Surround51 => 6,
            Self::Surround71 => 8,
        }
    }

    /// True when this layout renders a virtual 3D room to 2-channel binaural audio.
    pub const fn is_binaural(self) -> bool {
        matches!(self, Self::Binaural)
    }

    /// Picks the best Atmos output layout for a PipeWire sink with `channels`,
    /// `kind`, and the user's headphone [`SpatialMode`] preference.
    ///
    /// Multichannel sinks (6+ channels) always receive discrete surround audio.
    pub const fn from_sink(channels: u8, kind: DeviceKind, spatial: SpatialMode) -> Self {
        match channels {
            8.. => Self::Surround71,
            6..=7 => Self::Surround51,
            _ => match spatial {
                SpatialMode::On => Self::Binaural,
                SpatialMode::Off => Self::Stereo,
                SpatialMode::Auto => match kind {
                    DeviceKind::Headphones | DeviceKind::Bluetooth | DeviceKind::Usb => {
                        Self::Binaural
                    }
                    DeviceKind::Speaker | DeviceKind::Display => Self::Stereo,
                },
            },
        }
    }

    /// Short human-readable label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stereo => "stereo",
            Self::Binaural => "7.1.4 binaural",
            Self::Surround51 => "5.1",
            Self::Surround71 => "7.1",
        }
    }
}

/// Extracts the sample rate from an E-AC-3 `dec3` (`EC3SpecificBox`) payload,
/// defaulting to 48 kHz when `dec3` is empty (standard for Apple Music Atmos).
pub(crate) fn dec3_sample_rate(dec3: &[u8]) -> Result<u32> {
    if dec3.is_empty() {
        return Ok(48_000);
    }
    if dec3.len() < 3 {
        return Err(Error::Source("E-AC-3 dec3 config shorter than 3 bytes"));
    }
    let fscod = (dec3[2] >> 6) & 0x03;
    sample_rate(fscod)
}

/// The sample rate in an AC-3 `dac3` (`AC3SpecificBox`) payload.
fn dac3_sample_rate(dac3: &[u8]) -> Result<u32> {
    let [first, _, _, ..] = dac3 else {
        return Err(Error::Source("AC-3 dac3 config shorter than 3 bytes"));
    };
    sample_rate(first >> 6)
}

fn sample_rate(fscod: u8) -> Result<u32> {
    match fscod {
        0 => Ok(48_000),
        1 => Ok(44_100),
        2 => Ok(32_000),
        _ => Err(Error::Source("unsupported Dolby sample rate code")),
    }
}

enum Mode {
    Probe,
    Joc(Box<OpenJocSession>),
    Base(Box<BaseEac3>),
    Ac3(Box<Ac3>),
}

pub(crate) struct Eac3Decoder {
    layout: ChannelLayout,
    rate: u32,
    mode: Mode,
    /// Leading filter-delay frames to trim from `OpenJocSession` so output aligns
    /// with packet timestamps for seeking and quality handoffs.
    latency_trim: Option<usize>,
    drained: bool,
}

impl Eac3Decoder {
    pub(crate) fn new(dec3: &[u8], layout: ChannelLayout) -> Result<Self> {
        let rate = dec3_sample_rate(dec3)?;
        Ok(Self {
            layout,
            rate,
            mode: Mode::Probe,
            latency_trim: None,
            drained: false,
        })
    }

    pub(crate) fn new_ac3(dac3: &[u8], layout: ChannelLayout) -> Result<Self> {
        Ok(Self {
            layout,
            rate: dac3_sample_rate(dac3)?,
            mode: Mode::Ac3(Box::new(Ac3::new(layout))),
            latency_trim: None,
            drained: false,
        })
    }

    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    pub(crate) fn channels(&self) -> u8 {
        self.layout.channels()
    }

    /// Decodes one complete E-AC-3 access unit or AC-3 syncframe into interleaved full-scale `i32` PCM.
    /// Returns the number of decoded PCM frames written into `out`.
    pub(crate) fn decode(&mut self, packet: &[u8], out: &mut Vec<i32>) -> Result<usize> {
        out.clear();
        if matches!(self.mode, Mode::Probe) {
            self.init_mode(packet, out)?;
            return Ok(out.len() / usize::from(self.channels()));
        }
        match &mut self.mode {
            Mode::Joc(session) => {
                session
                    .push_packet(OpenJocPacket {
                        data: packet,
                        pts_samples: None,
                        discontinuity: false,
                        preroll: false,
                    })
                    .map_err(|e| Error::Eac3(e.to_string()))?;
                collect_joc_frames(session, self.rate, self.layout, &mut self.latency_trim, out)?;
            }
            Mode::Base(base) => {
                base.decode(packet, self.rate, out)?;
            }
            Mode::Ac3(ac3) => ac3.decode(packet, self.rate, out)?,
            Mode::Probe => unreachable!("probed above"),
        }
        Ok(out.len() / usize::from(self.channels()))
    }

    /// Flushes any trailing pipeline latency samples at EOF. Returns the number
    /// of flushed PCM frames written into `out`.
    pub(crate) fn drain(&mut self, out: &mut Vec<i32>) -> Result<usize> {
        out.clear();
        if self.drained {
            return Ok(0);
        }
        self.drained = true;
        if let Mode::Joc(session) = &mut self.mode {
            session.drain().map_err(|e| Error::Eac3(e.to_string()))?;
            collect_joc_frames(session, self.rate, self.layout, &mut self.latency_trim, out)?;
        }
        Ok(out.len() / usize::from(self.channels()))
    }

    fn init_mode(&mut self, first_packet: &[u8], out: &mut Vec<i32>) -> Result<()> {
        let frames = index_syncframes(first_packet).map_err(|e| Error::Eac3(e.to_string()))?;
        let units = group_access_units(&frames).map_err(|e| Error::Eac3(e.to_string()))?;
        let unit = *units
            .first()
            .ok_or_else(|| Error::Eac3("packet does not contain an E-AC-3 access unit".into()))?;
        if unit.sample_rate != self.rate {
            return Err(Error::Source(
                "E-AC-3 stream sample rate does not match container",
            ));
        }

        let has_joc = parse_joc_access_unit(first_packet, &frames, unit)
            .ok()
            .flatten()
            .is_some();
        if has_joc {
            let mut session = new_joc_session(self.layout)?;
            match session.push_packet(OpenJocPacket {
                data: first_packet,
                pts_samples: None,
                discontinuity: false,
                preroll: false,
            }) {
                Ok(_) => {
                    collect_joc_frames(
                        &mut session,
                        self.rate,
                        self.layout,
                        &mut self.latency_trim,
                        out,
                    )?;
                    self.mode = Mode::Joc(Box::new(session));
                    return Ok(());
                }
                Err(e) => {
                    log::warn!(
                        "lyra-audio: OpenJOC rejected JOC stream ({e}); falling back to E-AC-3 base decoder"
                    );
                }
            }
        }

        let mut base = BaseEac3::new(self.layout);
        base.decode_indexed(first_packet, &frames, unit, self.rate, out)?;
        self.mode = Mode::Base(Box::new(base));
        Ok(())
    }
}

fn new_joc_session(layout: ChannelLayout) -> Result<OpenJocSession> {
    let mut cfg = OpenJocConfig {
        // Analog dialnorm (unity) keeps Atmos loudness aligned with stereo
        // Apple Music tracks instead of applying a broadcast -12 dB cut.
        dialnorm: DialnormMode::Analog,
        drc: DrcPolicy::Disabled,
        validation_profile: ValidationProfile::Auto,
        ..OpenJocConfig::default()
    };
    match layout {
        ChannelLayout::Stereo => {
            cfg.render_mode = RenderMode::Stereo;
            cfg.downmix = DownmixPolicy::Auto;
        }
        ChannelLayout::Binaural => {
            cfg.render_mode = RenderMode::Binaural;
            cfg.speaker_layout = "7.1.4".to_owned();
            cfg.binaural = Some(BinauralConfig::from_sofa_bytes(
                SADIE_KU100_714_SOFA.to_vec(),
                "7.1.4",
                BinauralLfePolicy::EqualPowerDualMono,
            ));
        }
        ChannelLayout::Surround51 => {
            cfg.render_mode = RenderMode::Speaker;
            cfg.speaker_layout = "5.1".to_owned();
        }
        ChannelLayout::Surround71 => {
            cfg.render_mode = RenderMode::Speaker;
            cfg.speaker_layout = "7.1".to_owned();
        }
    }
    OpenJocSession::new(cfg).map_err(|e| Error::Eac3(e.to_string()))
}

fn collect_joc_frames(
    session: &mut OpenJocSession,
    expected_rate: u32,
    layout: ChannelLayout,
    latency_trim: &mut Option<usize>,
    out: &mut Vec<i32>,
) -> Result<()> {
    let expected_ch = usize::from(layout.channels());
    let gain = if layout.is_binaural() {
        BINAURAL_HEADROOM_GAIN
    } else {
        1.0
    };
    while let Some(frame) = session.receive_frame() {
        if frame.sample_rate != expected_rate || frame.channel_count != expected_ch {
            return Err(Error::Source(
                "E-AC-3 output format changed unexpectedly mid-stream",
            ));
        }
        let expected_samples = frame
            .sample_count
            .checked_mul(expected_ch)
            .ok_or(Error::Source("E-AC-3 frame sample count overflow"))?;
        if frame.interleaved_f32.len() != expected_samples {
            return Err(Error::Source("E-AC-3 frame buffer length mismatch"));
        }
        let trim = latency_trim.get_or_insert_with(|| session.latency_samples());
        let drop_frames = (*trim).min(frame.sample_count);
        *trim -= drop_frames;
        let start = drop_frames * expected_ch;
        let slice = &frame.interleaved_f32[start..];
        out.reserve(slice.len());
        out.extend(slice.iter().map(|&s| f32_to_i32(s * gain)));
    }
    Ok(())
}

/// Non-JOC E-AC-3 base decoder (plain Dolby Digital Plus 5.1 / stereo).
struct BaseEac3 {
    decoder: JocAccessUnitPcmDecoder,
    dither: Vec<f64>,
    layout: ChannelLayout,
}

impl BaseEac3 {
    fn new(layout: ChannelLayout) -> Self {
        let mut decoder = JocAccessUnitPcmDecoder::new();
        decoder.set_dialnorm_mode(DialnormMode::Analog);
        Self {
            decoder,
            dither: dither_table(),
            layout,
        }
    }

    fn decode(&mut self, packet: &[u8], expected_rate: u32, out: &mut Vec<i32>) -> Result<()> {
        let frames = index_syncframes(packet).map_err(|e| Error::Eac3(e.to_string()))?;
        let units = group_access_units(&frames).map_err(|e| Error::Eac3(e.to_string()))?;
        let unit = *units
            .first()
            .ok_or_else(|| Error::Eac3("packet does not contain an E-AC-3 access unit".into()))?;
        self.decode_indexed(packet, &frames, unit, expected_rate, out)
    }

    fn decode_indexed(
        &mut self,
        packet: &[u8],
        frames: &[openjoc_eac3::SyncframeIndexEntry],
        unit: openjoc_eac3::AccessUnitIndex,
        expected_rate: u32,
        out: &mut Vec<i32>,
    ) -> Result<()> {
        let planes = self
            .decoder
            .decode_pcm_planes_with_policy(
                packet,
                frames,
                unit,
                &self.dither,
                InternalBasePolicy::DynamicRange(DynamicRangeControl::Disabled),
            )
            .map_err(|e| Error::Eac3(e.to_string()))?;
        let pcm = &planes.compatibility_pcm;
        if pcm.sample_rate != expected_rate {
            return Err(Error::Source(
                "E-AC-3 sample rate changed unexpectedly mid-stream",
            ));
        }
        Planes {
            channels: &pcm.channels,
            locations: &pcm.channel_locations,
            lfe: pcm.lfe.as_deref(),
            downmix: pcm.downmix,
        }
        .mix(self.layout, out)
    }
}

/// AC-3 syncframes. The access unit decoder takes these only as the core of an E-AC-3 stream.
struct Ac3 {
    synthesizer: AudioPcmSynthesizer,
    dither: Vec<f64>,
    layout: ChannelLayout,
}

impl Ac3 {
    fn new(layout: ChannelLayout) -> Self {
        Self {
            synthesizer: AudioPcmSynthesizer::new(),
            dither: dither_table(),
            layout,
        }
    }

    fn decode(&mut self, packet: &[u8], expected_rate: u32, out: &mut Vec<i32>) -> Result<()> {
        let error = |e: openjoc_eac3::Eac3Error| Error::Eac3(e.to_string());
        for entry in index_syncframes(packet).map_err(error)? {
            if entry.header.sample_rate != expected_rate {
                return Err(Error::Source(
                    "AC-3 stream sample rate does not match container",
                ));
            }
            let frame = &packet[entry.offset..entry.offset + entry.header.frame_size];
            let info = parse_bsi(frame).map_err(error)?;
            if info.audio_coding_mode == 0 {
                return Err(Error::Source("AC-3 with two separate programmes"));
            }
            let mut locations = inspect_channel_locations(&info).map_err(error)?;
            locations.retain(|at| !matches!(at, ChannelLocation::Lfe(_)));
            // Without dialogue normalization and range compression, as for E-AC-3.
            let pcm = decode_audio_frame_pcm_with_policy(
                frame,
                &self.dither,
                &mut self.synthesizer,
                InternalBasePolicy::DynamicRange(DynamicRangeControl::Disabled),
            )
            .map_err(error)?;
            Planes {
                channels: &pcm.channels,
                locations: &locations,
                lfe: pcm.lfe.as_deref(),
                downmix: info.downmix,
            }
            .mix(self.layout, out)?;
        }
        Ok(())
    }
}

/// Gives a single surround channel, which the 2/1 and 3/1 modes have, to the `pair` of surround
/// speakers at 3 dB less each.
fn spread_centre_surround(
    slots: &mut [Option<(usize, f64)>],
    pair: [usize; 2],
    locations: &[ChannelLocation],
) {
    let centre = |at: &ChannelLocation| *at == ChannelLocation::Other(3);
    if let Some(idx) = locations.iter().position(centre) {
        for slot in pair {
            slots[slot].get_or_insert((idx, std::f64::consts::FRAC_1_SQRT_2));
        }
    }
}

/// The channels of a decoded frame.
struct Planes<'a> {
    channels: &'a [Vec<f64>],
    locations: &'a [ChannelLocation],
    lfe: Option<&'a [f64]>,
    downmix: DownmixMetadata,
}

impl Planes<'_> {
    /// Appends the frame to `out`, interleaved for `layout`.
    fn mix(&self, layout: ChannelLayout, out: &mut Vec<i32>) -> Result<()> {
        let pcm = self;
        let sample_count = pcm.channels.iter().map(Vec::len).min().unwrap_or(0);
        if sample_count == 0 {
            return Ok(());
        }
        match layout {
            ChannelLayout::Stereo | ChannelLayout::Binaural => {
                out.reserve(sample_count * 2);
                if pcm.locations == [ChannelLocation::Left, ChannelLocation::Right]
                    && pcm.channels.len() == 2
                    && pcm.lfe.is_none()
                {
                    let (left, right) = (&pcm.channels[0], &pcm.channels[1]);
                    for i in 0..sample_count {
                        out.push(f64_to_i32(left[i]));
                        out.push(f64_to_i32(right[i]));
                    }
                } else {
                    let matrix =
                        stereo_downmix_matrix(StereoDownmixMode::Auto, pcm.downmix, pcm.locations)
                            .map_err(|e| Error::Eac3(e.to_string()))?;
                    let lfe = matrix.lfe_coefficient().zip(pcm.lfe);
                    for i in 0..sample_count {
                        let (mut left, mut right) = (0.0_f64, 0.0_f64);
                        for (row, ch) in matrix.rows().iter().zip(pcm.channels) {
                            let s = ch[i];
                            left += row.left() * s;
                            right += row.right() * s;
                        }
                        if let Some((coeff, lfe_plane)) = lfe
                            && let Some(&s) = lfe_plane.get(i)
                        {
                            left += coeff * s;
                            right += coeff * s;
                        }
                        out.push(f64_to_i32(left));
                        out.push(f64_to_i32(right));
                    }
                }
            }
            ChannelLayout::Surround51 => {
                // [FL, FR, FC, LFE, Ls, Rs]
                out.reserve(sample_count * 6);
                let mut slots = [None::<(usize, f64)>; 6];
                for (idx, loc) in pcm.locations.iter().enumerate() {
                    let slot = match loc {
                        ChannelLocation::Left => Some(0),
                        ChannelLocation::Right => Some(1),
                        ChannelLocation::Centre => Some(2),
                        ChannelLocation::LeftSurround | ChannelLocation::LeftBack => Some(4),
                        ChannelLocation::RightSurround | ChannelLocation::RightBack => Some(5),
                        _ => None,
                    };
                    if let Some(s) = slot {
                        slots[s].get_or_insert((idx, 1.0));
                    }
                }
                spread_centre_surround(&mut slots, [4, 5], pcm.locations);
                let lfe = pcm.lfe;
                for i in 0..sample_count {
                    for (slot, &ch_idx) in slots.iter().enumerate() {
                        let sample = if slot == 3 {
                            lfe.and_then(|p| p.get(i)).copied().unwrap_or(0.0)
                        } else {
                            ch_idx
                                .and_then(|(c, gain)| Some(pcm.channels.get(c)?.get(i)? * gain))
                                .unwrap_or(0.0)
                        };
                        out.push(f64_to_i32(sample));
                    }
                }
            }
            ChannelLayout::Surround71 => {
                // [FL, FR, FC, LFE, Lb, Rb, Ls, Rs]
                out.reserve(sample_count * 8);
                let mut slots = [None::<(usize, f64)>; 8];
                for (idx, loc) in pcm.locations.iter().enumerate() {
                    let slot = match loc {
                        ChannelLocation::Left => Some(0),
                        ChannelLocation::Right => Some(1),
                        ChannelLocation::Centre => Some(2),
                        ChannelLocation::LeftBack => Some(4),
                        ChannelLocation::RightBack => Some(5),
                        ChannelLocation::LeftSurround => Some(6),
                        ChannelLocation::RightSurround => Some(7),
                        _ => None,
                    };
                    if let Some(s) = slot {
                        slots[s].get_or_insert((idx, 1.0));
                    }
                }
                spread_centre_surround(&mut slots, [6, 7], pcm.locations);
                let lfe = pcm.lfe;
                for i in 0..sample_count {
                    for (slot, &ch_idx) in slots.iter().enumerate() {
                        let sample = if slot == 3 {
                            lfe.and_then(|p| p.get(i)).copied().unwrap_or(0.0)
                        } else {
                            ch_idx
                                .and_then(|(c, gain)| Some(pcm.channels.get(c)?.get(i)? * gain))
                                .unwrap_or(0.0)
                        };
                        out.push(f64_to_i32(sample));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Deterministic xorshift32 dither table in [-0.25, +0.25], sized for any
/// six-block E-AC-3 access unit (matches `openjoc-api`'s internal table).
fn dither_table() -> Vec<f64> {
    let mut state = 0x6d2b_79f5_u32;
    (0..32_768)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (f64::from(state) / f64::from(u32::MAX) - 0.5) * 0.5
        })
        .collect()
}

#[inline]
fn f32_to_i32(sample: f32) -> i32 {
    f64_to_i32(f64::from(sample))
}

#[inline]
fn f64_to_i32(sample: f64) -> i32 {
    if !sample.is_finite() {
        return 0;
    }
    (sample * 2_147_483_648.0)
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dec3_sample_rates_and_layout_selection() {
        assert_eq!(dec3_sample_rate(&[]).unwrap(), 48_000);
        // 768 kbps, num_ind_sub=0, fscod=0 (48 kHz)
        assert_eq!(
            dec3_sample_rate(&[0x18, 0x00, 0x20, 0x0f, 0x00, 0x01, 0x10]).unwrap(),
            48_000
        );
        // fscod=1 (44.1 kHz)
        assert_eq!(dec3_sample_rate(&[0x00, 0x00, 0x40]).unwrap(), 44_100);
        // fscod=2 (32 kHz)
        assert_eq!(dec3_sample_rate(&[0x00, 0x00, 0x80]).unwrap(), 32_000);
        // fscod=3 (reserved)
        assert!(dec3_sample_rate(&[0x00, 0x00, 0xc0]).is_err());
        assert!(dec3_sample_rate(&[0x00, 0x00]).is_err());
        // As in Apple's files: 48 kHz, bsid 6, 3/2 with LFE, 448 kbps.
        assert_eq!(dac3_sample_rate(&[0x0c, 0x3d, 0xe0]).unwrap(), 48_000);
        assert!(dac3_sample_rate(&[0xcc, 0x3d, 0xe0]).is_err());
        assert!(dac3_sample_rate(&[0x0c, 0x3d]).is_err());

        // Auto enables binaural on Headphones, Bluetooth & USB DACs, stereo on Speakers/Display.
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Headphones, SpatialMode::Auto),
            ChannelLayout::Binaural
        );
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Bluetooth, SpatialMode::Auto),
            ChannelLayout::Binaural
        );
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Usb, SpatialMode::Auto),
            ChannelLayout::Binaural
        );
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Speaker, SpatialMode::Auto),
            ChannelLayout::Stereo
        );
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Display, SpatialMode::Auto),
            ChannelLayout::Stereo
        );
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Speaker, SpatialMode::On),
            ChannelLayout::Binaural
        );
        assert_eq!(
            ChannelLayout::from_sink(2, DeviceKind::Headphones, SpatialMode::Off),
            ChannelLayout::Stereo
        );
        // Multichannel sinks always receive discrete surround regardless of SpatialMode.
        for mode in [SpatialMode::Auto, SpatialMode::On, SpatialMode::Off] {
            assert_eq!(
                ChannelLayout::from_sink(6, DeviceKind::Display, mode),
                ChannelLayout::Surround51
            );
            assert_eq!(
                ChannelLayout::from_sink(8, DeviceKind::Display, mode),
                ChannelLayout::Surround71
            );
        }
    }

    #[test]
    fn embedded_sadie_sofa_initializes_binaural_joc_session() {
        let session = new_joc_session(ChannelLayout::Binaural).expect("binaural OpenJOC session");
        assert!(session.latency_samples() > 0);
    }

    #[test]
    fn float_conversion_clamps_and_handles_non_finite() {
        assert_eq!(f32_to_i32(0.0), 0);
        assert_eq!(f32_to_i32(1.0), i32::MAX);
        assert_eq!(f32_to_i32(1.5), i32::MAX);
        assert_eq!(f32_to_i32(-1.0), i32::MIN);
        assert_eq!(f32_to_i32(-2.0), i32::MIN);
        assert_eq!(f32_to_i32(f32::NAN), 0);
        assert_eq!(f32_to_i32(f32::INFINITY), 0);
    }
}
