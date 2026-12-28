//! E-AC-3 / Dolby Atmos and AC-3 / Dolby Audio decoder tests over raw access units.
//! Fixture: ffmpeg 5.1 E-AC-3 48 kHz 448 kbps (0.5 s, six distinct tones on FL/FR/FC/LFE/SL/SR).

use lyra_audio::{ChannelLayout, Decoder, Format, Mix, PacketSource};
use std::{collections::VecDeque, time::Duration};

const FIXTURE: &[u8] = include_bytes!("fixtures/eac3-51-48000.eac3");
/// Matches the fixture: 448 kbps, num_ind_sub=0, fscod=0 (48 kHz), bsid=16, acmod=7, lfeon=1.
const DEC3_51_48K: [u8; 5] = [0x0e, 0x00, 0x20, 0x0f, 0x00];

struct RawEac3Packets {
    packets: VecDeque<Vec<u8>>,
    discard: u64,
}

impl RawEac3Packets {
    fn open(discard: u64) -> Self {
        let frames = openjoc_eac3::index_syncframes(FIXTURE).unwrap();
        let units = openjoc_eac3::group_access_units(&frames).unwrap();
        let packets = units
            .into_iter()
            .map(|u| {
                let start = frames[u.first_frame].offset;
                let last = frames[u.first_frame + u.frame_count - 1];
                let end = last.offset + last.header.frame_size;
                FIXTURE[start..end].to_vec()
            })
            .collect();
        Self { packets, discard }
    }
}

impl PacketSource for RawEac3Packets {
    fn next_packet(&mut self) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.packets.pop_front())
    }

    fn discard_frames(&self) -> u64 {
        self.discard
    }
}

fn decode_all(layout: ChannelLayout, discard: u64) -> (Format, Vec<i32>) {
    let mut decoder = Decoder::eac3(
        &DEC3_51_48K,
        layout,
        Box::new(RawEac3Packets::open(discard)),
    )
    .unwrap();
    let format = decoder.format();
    let mut out = Vec::new();
    while let Some(block) = decoder.next_pcm().unwrap() {
        assert_eq!(block.rate, format.rate);
        assert_eq!(block.channels, format.channels);
        assert!(
            block
                .samples
                .len()
                .is_multiple_of(usize::from(block.channels))
        );
        out.extend_from_slice(block.samples);
    }
    (format, out)
}

#[test]
fn eac3_decodes_to_stereo_51_and_71() {
    let (fmt2, pcm2) = decode_all(ChannelLayout::Stereo, 0);
    assert_eq!(
        fmt2,
        Format {
            codec: "atmos",
            rate: 48_000,
            channels: 2,
        }
    );
    let frames2 = pcm2.len() / 2;
    assert_eq!(frames2, 16 * 1536, "16 6-block access units");
    let peak2 = pcm2.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!(
        f64::from(peak2) / 2f64.powi(31) > 0.15,
        "stereo downmix should carry signal, got peak {peak2}"
    );

    let (fmt6, pcm6) = decode_all(ChannelLayout::Surround51, 0);
    assert_eq!(
        fmt6,
        Format {
            codec: "atmos",
            rate: 48_000,
            channels: 6,
        }
    );
    assert_eq!(pcm6.len() / 6, frames2);
    // All 6 discrete channels carry signal in the 5.1 fixture.
    for ch in 0..6 {
        let peak = pcm6
            .iter()
            .skip(ch)
            .step_by(6)
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        assert!(
            f64::from(peak) / 2f64.powi(31) > 0.05,
            "channel {ch} is unexpectedly silent (peak {peak})"
        );
    }

    let (fmt8, pcm8) = decode_all(ChannelLayout::Surround71, 0);
    assert_eq!(
        fmt8,
        Format {
            codec: "atmos",
            rate: 48_000,
            channels: 8,
        }
    );
    assert_eq!(pcm8.len() / 8, frames2);

    // Non-JOC E-AC-3 falls back cleanly to stereo when Binaural is requested.
    let (fmt_bin, pcm_bin) = decode_all(ChannelLayout::Binaural, 0);
    assert_eq!(fmt_bin, fmt2);
    assert_eq!(pcm_bin, pcm2);
}

#[test]
fn eac3_discard_frames_trims_exact_multichannel_frames() {
    let (_, full) = decode_all(ChannelLayout::Surround51, 0);
    for discard in [0u64, 1, 1536, 2000] {
        let (_, trimmed) = decode_all(ChannelLayout::Surround51, discard);
        assert_eq!(trimmed, full[discard as usize * 6..], "discard={discard}");
    }
    let (_, empty) = decode_all(ChannelLayout::Stereo, u64::MAX);
    assert!(empty.is_empty());
}

#[test]
fn eac3_handoff_changes_channels_and_rate_cleanly() {
    let mut decoder = Decoder::eac3(
        &DEC3_51_48K,
        ChannelLayout::Surround51,
        Box::new(RawEac3Packets::open(0)),
    )
    .unwrap();
    let handoff = decoder.handoff();
    let first = decoder.next_pcm().unwrap().unwrap();
    assert_eq!((first.rate, first.channels), (48_000, 6));

    // Hand off to a 2ch stereo decoder at the same timeline.
    let stereo = Decoder::eac3(
        &DEC3_51_48K,
        ChannelLayout::Stereo,
        Box::new(RawEac3Packets::open(0)),
    )
    .unwrap();
    handoff.offer(stereo, Duration::ZERO);

    let switched = decoder.next_pcm().unwrap().unwrap();
    assert_eq!((switched.rate, switched.channels), (48_000, 2));
    assert_eq!(handoff.switches(), 1);
}

#[test]
fn eac3_rejects_corrupt_packet() {
    struct Corrupt;
    impl PacketSource for Corrupt {
        fn next_packet(
            &mut self,
        ) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Some(vec![0xde, 0xad, 0xbe, 0xef]))
        }
    }
    let mut decoder =
        Decoder::eac3(&DEC3_51_48K, ChannelLayout::Stereo, Box::new(Corrupt)).unwrap();
    assert!(decoder.next_pcm().is_err());
}

/// ffmpeg 5.1 AC-3, 48 kHz 448 kbps with bsid 6, as Apple's Dolby Audio. 0.5 s, one tone a
/// channel: FL 440, FR 660, FC 880, LFE 60, SL 1320, SR 1760 Hz, each at half of full scale.
const AC3_FIXTURE: &[u8] = include_bytes!("fixtures/ac3-51-48000.ac3");
const DAC3_51_48K: [u8; 3] = [0x0c, 0x3d, 0xe0];

struct Ac3Packets(std::slice::Chunks<'static, u8>);

impl PacketSource for Ac3Packets {
    fn next_packet(&mut self) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.next().map(<[u8]>::to_vec))
    }
}

fn decode_ac3(layout: ChannelLayout) -> (Format, Vec<f64>) {
    // 448 kbps for 1536 samples at 48 kHz.
    let packets = Box::new(Ac3Packets(AC3_FIXTURE.chunks(1792)));
    let mut decoder = Decoder::ac3(&DAC3_51_48K, layout, packets).unwrap();
    let mut out = Vec::new();
    while let Some(block) = decoder.next_pcm().unwrap() {
        out.extend(block.samples.iter().map(|&s| f64::from(s) / 2f64.powi(31)));
    }
    (decoder.format(), out)
}

/// The amplitude of `hz` in channel `ch`, over whole periods of 20 Hz.
fn tone(pcm: &[f64], channels: usize, ch: usize, hz: f64) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    const N: usize = 48_000 / 20 * 8;
    for i in 0..N {
        let at = std::f64::consts::TAU * hz * i as f64 / 48_000.0;
        let sample = pcm[(2_000 + i) * channels + ch];
        re += sample * at.cos();
        im += sample * at.sin();
    }
    2.0 * f64::hypot(re, im) / N as f64
}

#[test]
fn ac3_puts_every_channel_in_its_place() {
    let tones = [440.0, 660.0, 880.0, 60.0, 1320.0, 1760.0];
    for (layout, slots) in [
        (ChannelLayout::Surround51, [0, 1, 2, 3, 4, 5]),
        (ChannelLayout::Surround71, [0, 1, 2, 3, 6, 7]),
    ] {
        let (format, pcm) = decode_ac3(layout);
        let channels = usize::from(layout.channels());
        assert_eq!((format.codec, format.rate), ("dolby-audio", 48_000));
        assert_eq!(format.mix(), Mix::DolbyAudio);
        assert_eq!(usize::from(format.channels), channels);
        assert_eq!(pcm.len(), 16 * 1536 * channels);
        for ch in 0..channels {
            for (hz, slot) in tones.iter().zip(slots) {
                let level = tone(&pcm, channels, ch, *hz);
                if ch == slot {
                    assert!((level - 0.5).abs() < 0.01, "{layout:?} {ch} {hz}: {level}");
                } else {
                    assert!(level < 0.001, "{layout:?} {ch} {hz}: {level}");
                }
            }
        }
    }
}

#[test]
fn ac3_mixes_to_stereo_without_a_binaural_rendering() {
    let (format, pcm) = decode_ac3(ChannelLayout::Stereo);
    assert_eq!((format.codec, format.channels), ("dolby-audio", 2));
    assert_eq!(format.mix(), Mix::DolbyAudioInStereo);
    for (ch, own, other) in [(0, [440.0, 1320.0], 660.0), (1, [660.0, 1760.0], 440.0)] {
        for hz in own.into_iter().chain([880.0]) {
            assert!(tone(&pcm, 2, ch, hz) > 0.1, "channel {ch} lacks {hz} Hz");
        }
        assert!(tone(&pcm, 2, ch, other) < 0.001);
    }
    assert!(pcm.iter().all(|s| s.abs() < 1.0), "clipped");
    assert_eq!(decode_ac3(ChannelLayout::Binaural), (format, pcm));
}

/// ffmpeg 3/1 AC-3, 48 kHz 192 kbps, 0.5 s: FL 440, FR 660, FC 880 and one surround channel of
/// 1320 Hz, each at half of full scale.
#[test]
fn ac3_gives_a_single_surround_channel_to_both_speakers() {
    const FIXTURE: &[u8] = include_bytes!("fixtures/ac3-40-48000.ac3");
    for (layout, pair) in [
        (ChannelLayout::Surround51, [4, 5]),
        (ChannelLayout::Surround71, [6, 7]),
    ] {
        let packets = Box::new(Ac3Packets(FIXTURE.chunks(768)));
        // 48 kHz, bsid 8, 3/1 without LFE, 192 kbps.
        let mut decoder = Decoder::ac3(&[0x10, 0x29, 0x40], layout, packets).unwrap();
        let mut pcm = Vec::new();
        while let Some(block) = decoder.next_pcm().unwrap() {
            pcm.extend(block.samples.iter().map(|&s| f64::from(s) / 2f64.powi(31)));
        }
        let channels = usize::from(layout.channels());
        for ch in 0..channels {
            let level = tone(&pcm, channels, ch, 1320.0);
            let want = if pair.contains(&ch) {
                0.5 / 2f64.sqrt()
            } else {
                0.0
            };
            assert!((level - want).abs() < 0.01, "{layout:?} {ch}: {level}");
        }
        assert!((tone(&pcm, channels, 2, 880.0) - 0.5).abs() < 0.01);
    }
}

#[test]
fn ac3_rejects_corrupt_packets_and_configs() {
    let mut broken = AC3_FIXTURE[..1792].to_vec();
    broken[900] ^= 0xff;
    for packet in [vec![0xde, 0xad, 0xbe, 0xef], broken] {
        let packet: &'static [u8] = packet.leak();
        let packets = Box::new(Ac3Packets(packet.chunks(1792)));
        let mut decoder = Decoder::ac3(&DAC3_51_48K, ChannelLayout::Stereo, packets).unwrap();
        assert!(decoder.next_pcm().is_err());
    }
    let packets = Box::new(Ac3Packets(AC3_FIXTURE.chunks(1792)));
    assert!(Decoder::ac3(&[], ChannelLayout::Stereo, packets).is_err());
}
