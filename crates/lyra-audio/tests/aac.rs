//! Decoder::aac over raw access units must match Decoder::open on the same file, which leaves out
//! the encoder's padding.
//! Fixtures: ffmpeg AAC-LC 44.1 kHz stereo (aac-44100: two sines; aac-loud: a
//! full-scale square, whose decoded overshoot must clamp).

use lyra_audio::{Decoder, Error, Format, Mix, PacketSource};
use std::{fs::File, path::PathBuf, time::Duration};
use symphonia::core::{
    formats::{FormatReader, TrackType, probe::Hint},
    io::MediaSourceStream,
};

type SourceResult = Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>>;

/// Apple Music's DecoderSpecificInfo: AAC-LC 44.1 kHz stereo plus 6 stray bytes.
const APPLE_ASC: [u8; 8] = [0x12, 0x10, 0x06, 0x80, 0x80, 0x80, 0x01, 0x02];

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{name}.m4a"))
}

struct Mp4Packets {
    reader: Box<dyn FormatReader>,
    track: u32,
    discard: u64,
}

impl Mp4Packets {
    /// The track's packets and Symphonia's extra data (the AudioSpecificConfig).
    fn open(name: &str) -> (Mp4Packets, Vec<u8>) {
        let file = File::open(fixture(name)).unwrap();
        let reader = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                MediaSourceStream::new(Box::new(file), Default::default()),
                Default::default(),
                Default::default(),
            )
            .unwrap();
        let track = reader.default_track(TrackType::Audio).unwrap();
        let asc = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .and_then(|p| p.extra_data.clone())
            .unwrap()
            .into_vec();
        let track = track.id;
        let packets = Mp4Packets {
            reader,
            track,
            discard: 0,
        };
        (packets, asc)
    }
}

impl PacketSource for Mp4Packets {
    fn next_packet(&mut self) -> SourceResult {
        while let Some(packet) = self.reader.next_packet()? {
            if packet.track_id == self.track {
                return Ok(Some(packet.data.into_vec()));
            }
        }
        Ok(None)
    }

    fn discard_frames(&self) -> u64 {
        self.discard
    }
}

fn pcm(decoder: &mut Decoder) -> Vec<i32> {
    let mut out = Vec::new();
    while let Some(block) = decoder.next_block().unwrap() {
        assert!(block.len().is_multiple_of(2) && !block.is_empty());
        out.extend_from_slice(block);
    }
    out
}

/// Every packet of the file, with the encoder's delay and padding.
fn whole_pcm(name: &str) -> Vec<i32> {
    let (source, asc) = Mp4Packets::open(name);
    pcm(&mut Decoder::aac(&asc, Box::new(source)).unwrap())
}

#[test]
fn binaural_aac_keeps_its_own_mix_and_other_formats_stay_unchanged() {
    let (streamed, plain) = (Mp4Packets::open("aac-44100"), Mp4Packets::open("aac-44100"));
    let (binaural_source, binaural_asc) = streamed;
    let (plain_source, plain_asc) = plain;
    let mut binaural = Decoder::aac_binaural(&binaural_asc, Box::new(binaural_source)).unwrap();
    let mut stereo = Decoder::aac(&plain_asc, Box::new(plain_source)).unwrap();
    assert_eq!(binaural.format().codec, "aac-binaural");
    assert_eq!(
        (binaural.format().rate, binaural.format().channels),
        (44_100, 2)
    );
    assert_eq!(binaural.format().mix(), Mix::Binaural);
    assert_eq!(stereo.format().codec, "aac");
    assert_eq!(stereo.format().mix(), Mix::Stereo);

    let block = binaural.next_pcm().unwrap().expect("binaural AAC block");
    assert_eq!(block.mix, Mix::Binaural);
    let stereo_block = stereo.next_pcm().unwrap().expect("plain AAC block");
    assert_eq!(stereo_block.mix, Mix::Stereo);
    // Every existing mix keeps its old codec mapping.
    let mapped = |codec, channels| {
        Format {
            codec,
            rate: 48_000,
            channels,
        }
        .mix()
    };
    assert_eq!(mapped("atmos", 2), Mix::Atmos);
    assert_eq!(mapped("dolby-audio", 6), Mix::DolbyAudio);
    assert_eq!(mapped("dolby-audio", 2), Mix::DolbyAudioInStereo);
    assert_eq!(mapped("aac", 2), Mix::Stereo);
    assert_eq!(mapped("alac", 2), Mix::Stereo);
    assert_eq!(mapped("aac-binaural", 2), Mix::Binaural);
}

#[test]
fn packets_match_the_file() {
    let (source, asc) = Mp4Packets::open("aac-44100");
    // lyra-stream's esds parser hands over exactly Symphonia's extra data.
    let (_, init) =
        lyra_stream::fmp4::Reader::new(File::open(fixture("aac-44100")).unwrap()).unwrap();
    assert_eq!(&init.codec, b"mp4a");
    assert_eq!(init.codec_config, asc);
    assert_eq!((init.sample_rate, init.channels, init.bits), (44100, 2, 16));
    assert_eq!(init.priming, 1024, "ffmpeg's AAC encoder delay");

    let mut streamed = Decoder::aac(&init.codec_config, Box::new(source)).unwrap();
    assert_eq!(
        streamed.format(),
        Format {
            codec: "aac",
            rate: 44100,
            channels: 2,
        }
    );
    let streamed = pcm(&mut streamed);
    let file = pcm(&mut Decoder::open(fixture("aac-44100")).unwrap());
    assert_eq!(file.len(), 13230 * 2);
    let song = &streamed[1024 * 2..][..file.len()];
    assert!(song == file, "PCM differs from Decoder::open");
    // 0.3 s of audio plus encoder delay and padding, in whole 1024-frame packets.
    let frames = streamed.len() / 2;
    assert!(frames.is_multiple_of(1024) && (13230..13230 + 3 * 1024).contains(&frames));
    // Not silence: the 1 kHz sine at -6 dBFS is on the left channel.
    let peak = streamed
        .iter()
        .step_by(2)
        .map(|s| s.unsigned_abs())
        .max()
        .unwrap();
    assert!(
        (0.45..0.55).contains(&(f64::from(peak) / 2f64.powi(31))),
        "{peak}"
    );
}

#[test]
fn apple_config_with_trailing_bytes_decodes_the_same() {
    let (source, _) = Mp4Packets::open("aac-44100");
    let mut decoder = Decoder::aac(&APPLE_ASC, Box::new(source)).unwrap();
    assert_eq!(decoder.format().rate, 44100);
    assert!(pcm(&mut decoder) == whole_pcm("aac-44100"));
}

#[test]
fn discard_frames_trims_across_packets() {
    let file = whole_pcm("aac-44100");
    for discard in [0, 1, 1024, 1500, 2112] {
        let (mut source, asc) = Mp4Packets::open("aac-44100");
        source.discard = discard;
        let got = pcm(&mut Decoder::aac(&asc, Box::new(source)).unwrap());
        assert!(got == file[discard as usize * 2..], "discard {discard}");
    }
    // Discarding everything leaves an empty stream, not an error.
    let (mut source, asc) = Mp4Packets::open("aac-44100");
    source.discard = u64::MAX;
    assert!(pcm(&mut Decoder::aac(&asc, Box::new(source)).unwrap()).is_empty());
}

#[test]
fn overshoot_clamps_to_full_scale() {
    let (source, asc) = Mp4Packets::open("aac-loud");
    let got = pcm(&mut Decoder::aac(&asc, Box::new(source)).unwrap());
    // The decoder's f32 exceeds ±1.0 here (Gibbs overshoot); both rails are hit, not wrapped.
    let clipped = |rail: i32| got.iter().filter(|&&s| s == rail).count();
    assert!(clipped(i32::MAX) > 10 && clipped(i32::MIN) > 10);
}

#[test]
fn unsupported_configs_are_rejected() {
    let cases: [(&[u8], &str); 4] = [
        (&[0x12], "1-byte ASC"),
        (&[0x2b, 0x92, 0x08, 0x00], "HE-AAC"),
        (&[0x12, 0x08], "AAC-LC mono"),
        (&[0x12, 0x30], "AAC-LC 5.1"),
    ];
    for (asc, what) in cases {
        let (source, _) = Mp4Packets::open("aac-44100");
        assert!(Decoder::aac(asc, Box::new(source)).is_err(), "{what}");
    }
    let (source, _) = Mp4Packets::open("aac-44100");
    assert!(matches!(
        Decoder::aac(&[0x12, 0x08], Box::new(source)),
        Err(Error::Source(_) | Error::Decode(_))
    ));
}

/// `aac-loud`, whose index comes last, with an `iTunSMPB` tag instead of its edit list.
fn tagged_file(delay: u32, frames: u32) -> Vec<u8> {
    let atom = |name: &[u8; 4], body: &[u8]| {
        let size = (8 + body.len() as u32).to_be_bytes();
        [&size[..], name, body].concat()
    };
    let tag = atom(
        b"----",
        &[
            atom(b"mean", b"\0\0\0\0com.apple.iTunes"),
            atom(b"name", b"\0\0\0\0iTunSMPB"),
            atom(
                b"data",
                format!("\0\0\0\x01\0\0\0\0 00000000 {delay:08X} 00000000 {frames:016X}")
                    .as_bytes(),
            ),
        ]
        .concat(),
    );
    let meta = [&[0; 4][..], &atom(b"ilst", &tag)].concat();
    let udta = atom(b"udta", &atom(b"meta", &meta));

    let mut file = std::fs::read(fixture("aac-loud")).unwrap();
    let find = |file: &[u8], name: &[u8]| file.windows(4).position(|w| w == name).unwrap();
    let edits = find(&file, b"edts");
    file[edits..edits + 4].copy_from_slice(b"free");
    let moov = find(&file, b"moov") - 4;
    file.extend(udta);
    let size = (file.len() - moov) as u32;
    file[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
    file
}

#[test]
fn a_file_plays_what_its_itunes_tag_says() {
    let path = std::env::temp_dir().join(format!("lyra-smpb-{}.m4a", std::process::id()));
    std::fs::write(&path, tagged_file(1100, 3000)).unwrap();
    let got = pcm(&mut Decoder::open(&path).unwrap());
    std::fs::remove_file(&path).unwrap();
    assert_eq!(got.len(), 3000 * 2);
    assert!(got == whole_pcm("aac-loud")[1100 * 2..][..3000 * 2]);
}

#[test]
fn a_file_seek_counts_from_the_first_sound() {
    let song = pcm(&mut Decoder::open(fixture("aac-44100")).unwrap());
    let total = song.len() / 2;
    for at in [1, 1000, 4410, 9999] {
        let start = Duration::from_nanos((at as u64 * 1_000_000_000).div_ceil(44_100));
        let mut decoder = Decoder::open_at(fixture("aac-44100"), start).unwrap();
        let rest = pcm(&mut decoder);
        assert_eq!(rest.len() / 2, total - at, "seek to frame {at}");
        assert_eq!(
            decoder.decoded().as_millis(),
            (total - at) as u128 * 10 / 441
        );
        // The first packet lacks the overlap with the one before it.
        let same = rest[2048 * 2..]
            .iter()
            .zip(&song[(at + 2048) * 2..])
            .all(|(a, b)| a.abs_diff(*b) < 1 << 16);
        assert!(same, "seek to frame {at} plays another part");
    }
    // The very end is an end, not an error.
    let end = Duration::from_millis(300);
    assert!(pcm(&mut Decoder::open_at(fixture("aac-44100"), end).unwrap()).len() <= 2);
}
