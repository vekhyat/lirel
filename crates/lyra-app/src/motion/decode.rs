//! Built-in H.264 decoding for animated covers on Linux.
//!
//! The MP4 is parsed with `re_mp4` and each access unit is decoded with the
//! statically linked OpenH264 decoder. Only one RGBA frame is kept alive at a
//! time, frames are paced by their presentation timestamps, and every input
//! boundary is capped before allocating.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use openh264::OpenH264API;
use openh264::decoder::{DecodedYUV, Decoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use re_mp4::{Mp4, StsdBoxContent, TrackKind};

use super::Gate;

pub(super) const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_SAMPLES: usize = 4096;
pub(super) const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_WIDTH: usize = 2048;
pub(super) const MAX_HEIGHT: usize = 2048;
pub(super) const MAX_PIXELS: u64 = 4 * 1024 * 1024;
pub(super) const MAX_DURATION: Duration = Duration::from_secs(120);
const START_CODE: [u8; 4] = [0, 0, 0, 1];
const MAX_HEADER_BYTES: usize = 1024 * 1024;
const MIN_LOOP_LENGTH: Duration = Duration::from_millis(10);
const MAX_CODED_DIMENSION: u64 = 4096;
const MAX_CODED_PIXELS: u64 = 8 * 1024 * 1024;

pub(super) struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One validated, standalone H.264 MP4 ready to decode.
pub(super) struct Film {
    packets: Vec<Vec<u8>>,
    /// Presentation time of each decoded picture, from the first picture, in order.
    times: Vec<Duration>,
    length: Duration,
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Result<u32, String> {
        let byte = self
            .data
            .get(self.bit / 8)
            .ok_or_else(|| "animated cover has a truncated SPS".to_string())?;
        let value = u32::from((*byte >> (7 - (self.bit % 8))) & 1);
        self.bit += 1;
        Ok(value)
    }

    fn read_bits(&mut self, count: u32) -> Result<u32, String> {
        if count > 32 {
            return Err("animated cover has an invalid SPS field".into());
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()?;
        }
        Ok(value)
    }

    fn read_ue(&mut self) -> Result<u32, String> {
        let mut zeros = 0u32;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err("animated cover has an invalid SPS value".into());
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let rest = self.read_bits(zeros)?;
        Ok((((1u64 << zeros) - 1) + u64::from(rest)) as u32)
    }

    fn read_se(&mut self) -> Result<i32, String> {
        let value = self.read_ue()?;
        if value == 0 {
            return Ok(0);
        }
        let magnitude = i64::from(value.div_ceil(2));
        Ok((if value % 2 == 0 {
            -magnitude
        } else {
            magnitude
        }) as i32)
    }
}

/// Reads display dimensions from a baseline/high-profile 4:2:0 H.264 SPS without involving
/// the decoder, so oversized pictures are rejected before OpenH264 allocates anything.
fn sps_dimensions(unit: &[u8]) -> Result<(usize, usize), String> {
    if unit.is_empty() || unit[0] & 0x1f != 7 {
        return Err("animated cover has an invalid SPS".into());
    }
    let mut rbsp = Vec::with_capacity(unit.len());
    let mut zeros = 0usize;
    for &byte in &unit[1..] {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(byte);
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    let mut reader = BitReader::new(&rbsp);
    let profile = reader.read_bits(8)?;
    let _constraints = reader.read_bits(8)?;
    let _level = reader.read_bits(8)?;
    if reader.read_ue()? > 31 {
        return Err("animated cover has an invalid SPS id".into());
    }
    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane = false;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = reader.read_ue()?;
        if chroma_format_idc > 3 {
            return Err("animated cover has an invalid chroma format".into());
        }
        if chroma_format_idc == 3 {
            separate_colour_plane = reader.read_bit()? == 1;
        }
        let bit_depth_luma = reader.read_ue()?;
        let bit_depth_chroma = reader.read_ue()?;
        if bit_depth_luma != 0 || bit_depth_chroma != 0 {
            return Err("animated cover is not 8-bit H.264".into());
        }
        let _bypass = reader.read_bit()?;
        if reader.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for index in 0..count {
                if reader.read_bit()? == 1 {
                    let size = if index < 6 { 16 } else { 64 };
                    let mut last = 8i32;
                    let mut next = 8i32;
                    for _ in 0..size {
                        if next != 0 {
                            let delta = reader.read_se()?;
                            next = (last + delta).rem_euclid(256);
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    if chroma_format_idc != 1 || separate_colour_plane {
        return Err("animated cover is not 4:2:0 H.264".into());
    }
    if reader.read_ue()? > 12 {
        return Err("animated cover has an invalid frame number width".into());
    }
    let poc_type = reader.read_ue()?;
    if poc_type == 0 {
        let _ = reader.read_ue()?;
    } else if poc_type == 1 {
        let _ = reader.read_bit()?;
        let _ = reader.read_se()?;
        let _ = reader.read_se()?;
        let cycle = reader.read_ue()?;
        if cycle > 255 {
            return Err("animated cover has an invalid SPS order count".into());
        }
        for _ in 0..cycle {
            let _ = reader.read_se()?;
        }
    } else if poc_type > 2 {
        return Err("animated cover has an invalid SPS order type".into());
    }
    let _max_ref_frames = reader.read_ue()?;
    let _gaps = reader.read_bit()?;
    let width_mbs = reader
        .read_ue()?
        .checked_add(1)
        .ok_or("SPS width overflow")?;
    let height_map_units = reader
        .read_ue()?
        .checked_add(1)
        .ok_or("SPS height overflow")?;
    let frame_mbs_only = reader.read_bit()?;
    if frame_mbs_only == 0 {
        let _mbaff = reader.read_bit()?;
    }
    let _direct = reader.read_bit()?;
    let crop = reader.read_bit()? == 1;
    let mut crops = [0u32; 4];
    if crop {
        for value in &mut crops {
            *value = reader.read_ue()?;
        }
    }
    let coded_width = u64::from(width_mbs) * 16;
    let coded_height = u64::from(height_map_units) * 16 * u64::from(2 - frame_mbs_only);
    if coded_width > MAX_CODED_DIMENSION
        || coded_height > MAX_CODED_DIMENSION
        || coded_width.saturating_mul(coded_height) > MAX_CODED_PIXELS
    {
        return Err("animated cover SPS dimensions are too large".into());
    }
    let crop_unit_x = 2usize;
    let crop_unit_y = 2usize * (2 - frame_mbs_only as usize);
    let crop_x = (crops[0] as usize + crops[1] as usize)
        .checked_mul(crop_unit_x)
        .ok_or("SPS crop overflow")?;
    let crop_y = (crops[2] as usize + crops[3] as usize)
        .checked_mul(crop_unit_y)
        .ok_or("SPS crop overflow")?;
    let width = (coded_width as usize)
        .checked_sub(crop_x)
        .filter(|width| *width > 0)
        .ok_or("animated cover has invalid SPS crop")?;
    let height = (coded_height as usize)
        .checked_sub(crop_y)
        .filter(|height| *height > 0)
        .ok_or("animated cover has invalid SPS crop")?;
    Ok((width, height))
}

fn validate_dimensions(entry: (usize, usize), sps: (usize, usize)) -> Result<(), String> {
    check_dimensions(sps.0, sps.1)?;
    if entry != (0, 0) {
        check_dimensions(entry.0, entry.1)?;
        if entry != sps {
            return Err("animated cover dimensions do not match its SPS".into());
        }
    }
    Ok(())
}

impl Film {
    pub(super) fn parse(video: &[u8]) -> Result<Self, String> {
        if video.is_empty() || video.len() > MAX_INPUT_BYTES {
            return Err("animated cover has an invalid size".into());
        }
        let mp4 = Mp4::read_bytes(video).map_err(|error| error.to_string())?;
        let track = mp4
            .tracks()
            .values()
            .find(|track| track.kind == Some(TrackKind::Video))
            .ok_or_else(|| "animated cover has no video track".to_string())?;
        if track.samples.is_empty() || track.samples.len() > MAX_SAMPLES {
            return Err("animated cover has an unsupported frame count".into());
        }
        let StsdBoxContent::Avc1(avc1) = &track.trak(&mp4).mdia.minf.stbl.stsd.contents else {
            return Err("animated cover is not H.264 video".into());
        };
        let config = &avc1.avcc.contents;
        let length_size = usize::from(config.length_size_minus_one & 3) + 1;
        if !matches!(length_size, 1 | 2 | 4) {
            return Err("animated cover has an invalid NAL length size".into());
        }
        let mut primary_sps = None;
        for unit in &config.sequence_parameter_sets {
            let dimensions = sps_dimensions(&unit.bytes)?;
            check_dimensions(dimensions.0, dimensions.1)?;
            if primary_sps.is_none() {
                primary_sps = Some(dimensions);
            }
        }
        let sps = primary_sps.ok_or_else(|| "animated cover has no SPS".to_string())?;
        validate_dimensions((usize::from(avc1.width), usize::from(avc1.height)), sps)?;
        let initial_sps: Vec<&[u8]> = config
            .sequence_parameter_sets
            .iter()
            .map(|unit| &unit.bytes[..])
            .collect();

        let mut headers = Vec::new();
        for unit in config
            .sequence_parameter_sets
            .iter()
            .chain(&config.picture_parameter_sets)
        {
            if unit.bytes.is_empty() {
                continue;
            }
            if headers
                .len()
                .checked_add(START_CODE.len() + unit.bytes.len())
                .is_none_or(|len| len > MAX_HEADER_BYTES)
            {
                return Err("animated cover has oversized decoder headers".into());
            }
            headers.extend_from_slice(&START_CODE);
            headers.extend_from_slice(&unit.bytes);
        }

        let mut packets = Vec::with_capacity(track.samples.len());
        let mut total = 0usize;
        for (index, sample) in track.samples.iter().enumerate() {
            let bytes = video
                .get(sample.byte_range())
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| "animated cover is cut short".to_string())?;
            let mut packet =
                Vec::with_capacity(bytes.len().saturating_add(headers.len()).saturating_add(16));
            if sample.is_sync || index == 0 {
                packet.extend_from_slice(&headers);
            }
            validate_in_band_sps(bytes, length_size, sps, &initial_sps)?;
            with_start_codes(bytes, length_size, &mut packet)
                .ok_or_else(|| "animated cover has a damaged picture".to_string())?;
            total = total
                .checked_add(packet.len())
                .filter(|total| *total <= MAX_PACKET_BYTES)
                .ok_or_else(|| "animated cover expands beyond the decode limit".to_string())?;
            packets.push(packet);
        }

        let mut shown: Vec<i64> = track
            .samples
            .iter()
            .map(|sample| {
                let distance = sample
                    .composition_timestamp
                    .wrapping_sub(sample.decode_timestamp);
                sample
                    .decode_timestamp
                    .wrapping_add(i64::from(distance as i32))
            })
            .collect();
        shown.sort_unstable();
        let first = *shown
            .first()
            .ok_or_else(|| "animated cover has no frames".to_string())?;
        let scale = track.timescale.max(1) as f64;
        let at = |time: i64| {
            let secs =
                ((time.wrapping_sub(first)).max(0) as f64 / scale).min(MAX_DURATION.as_secs_f64());
            Duration::from_secs_f64(secs)
        };
        let times: Vec<Duration> = shown.iter().map(|&time| at(time)).collect();
        let last_time = *times.last().unwrap_or(&Duration::ZERO);
        let tail =
            (track.samples.last().map_or(0, |sample| sample.duration) as f64 / scale).max(0.0);
        let length = (last_time + Duration::from_secs_f64(tail))
            .min(MAX_DURATION)
            .max(MIN_LOOP_LENGTH);
        Ok(Self {
            packets,
            times,
            length,
        })
    }

    #[cfg(test)]
    fn decode_all(&self) -> Result<Vec<Frame>, String> {
        let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
        let mut decoder = Decoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|error| error.to_string())?;
        let mut frames = Vec::new();
        for packet in &self.packets {
            if let Some(picture) = decoder.decode(packet).map_err(|error| error.to_string())? {
                frames.push(frame(&picture)?);
            }
        }
        for picture in decoder
            .flush_remaining()
            .map_err(|error| error.to_string())?
        {
            frames.push(frame(&picture)?);
        }
        Ok(frames)
    }
}

/// Length-prefixed NAL units become Annex B packets with start codes.
fn with_start_codes(mut bytes: &[u8], length_size: usize, out: &mut Vec<u8>) -> Option<()> {
    while !bytes.is_empty() {
        let (length, rest) = bytes.split_at_checked(length_size)?;
        let length = length
            .iter()
            .fold(0usize, |all, byte| (all << 8) | usize::from(*byte));
        if length == 0 {
            return None;
        }
        let (unit, rest) = rest.split_at_checked(length)?;
        let needed = out.len().checked_add(START_CODE.len() + unit.len())?;
        if needed > MAX_PACKET_BYTES {
            return None;
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(unit);
        bytes = rest;
    }
    (!out.is_empty()).then_some(())
}

/// In-band SPS units are validated against the AVC configuration before any decoder is
/// created. Repeated identical SPS units are allowed; changed parameters are rejected.
fn validate_in_band_sps(
    mut bytes: &[u8],
    length_size: usize,
    expected: (usize, usize),
    initial_sps: &[&[u8]],
) -> Result<(), String> {
    while !bytes.is_empty() {
        let (length, rest) = bytes
            .split_at_checked(length_size)
            .ok_or_else(|| "animated cover is cut short".to_string())?;
        let length = length
            .iter()
            .fold(0usize, |all, byte| (all << 8) | usize::from(*byte));
        if length == 0 {
            return Err("animated cover has a damaged picture".into());
        }
        let (unit, rest) = rest
            .split_at_checked(length)
            .ok_or_else(|| "animated cover has a damaged picture".to_string())?;
        if unit.first().is_some_and(|header| header & 0x1f == 7) {
            let dimensions = sps_dimensions(unit)?;
            check_dimensions(dimensions.0, dimensions.1)?;
            if dimensions != expected {
                return Err("animated cover changes its SPS dimensions".into());
            }
            if !initial_sps.iter().any(|known| *known == unit) {
                return Err("animated cover changes its SPS parameters".into());
            }
        }
        bytes = rest;
    }
    Ok(())
}

/// Play `video` on the current thread until the gate stops it or pauses it.
/// Pausing restarts the loop from the first frame once motion is allowed again.
pub(super) fn run(video: Vec<u8>, gate: Arc<Gate>, publish: impl Fn(Frame)) -> Result<(), String> {
    let film = Film::parse(&video)?;
    drop(video);
    play_film(&film, gate, publish)
}

fn play_film(film: &Film, gate: Arc<Gate>, publish: impl Fn(Frame)) -> Result<(), String> {
    loop {
        if !gate.wait_active() {
            return Ok(());
        }
        let start = Instant::now();
        let produced = Cell::new(0usize);
        let count = |frame: Frame| {
            produced.set(produced.get() + 1);
            publish(frame);
        };
        if !decode_pass(film, &gate, start, &count)? {
            continue;
        }
        if produced.get() == 0 {
            return Err("animated cover decoded no frames".into());
        }
        let _ = gate.wait_until(start + film.length);
    }
}

/// Decodes one pass, waiting for each picture's presentation time before showing it.
/// Returns false when paused or stopped before the pass finished.
fn decode_pass(
    film: &Film,
    gate: &Gate,
    start: Instant,
    publish: &impl Fn(Frame),
) -> Result<bool, String> {
    let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    let mut decoder = Decoder::with_api_config(OpenH264API::from_source(), config)
        .map_err(|error| error.to_string())?;
    let mut times = film.times.iter();
    for packet in &film.packets {
        if gate.is_stopped() || !gate.is_active() {
            return Ok(false);
        }
        if let Some(picture) = decoder.decode(packet).map_err(|error| error.to_string())?
            && !show(&picture, &mut times, gate, start, publish)?
        {
            return Ok(false);
        }
    }
    for picture in decoder
        .flush_remaining()
        .map_err(|error| error.to_string())?
    {
        if !show(&picture, &mut times, gate, start, publish)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn show(
    picture: &DecodedYUV,
    times: &mut std::slice::Iter<'_, Duration>,
    gate: &Gate,
    start: Instant,
    publish: &impl Fn(Frame),
) -> Result<bool, String> {
    let Some(time) = times.next() else {
        return Ok(true);
    };
    let frame = frame(picture)?;
    if !gate.wait_until(start + *time) {
        return Ok(false);
    }
    publish(frame);
    Ok(true)
}

fn check_dimensions(width: usize, height: usize) -> Result<(u32, u32), String> {
    if width == 0
        || height == 0
        || width > MAX_WIDTH
        || height > MAX_HEIGHT
        || (width as u64).saturating_mul(height as u64) > MAX_PIXELS
    {
        return Err("animated cover frame is too large".into());
    }
    Ok((width as u32, height as u32))
}

/// Whether a YUV420 picture can be addressed safely with its reported strides.
fn plane_bounds(width: usize, height: usize, stride: usize, len: usize) -> Option<usize> {
    let needed = height
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(width)?;
    (needed <= len).then_some(needed)
}

fn frame(picture: &DecodedYUV) -> Result<Frame, String> {
    let (width, height) = picture.dimensions();
    let (width, height) = check_dimensions(width, height)?;
    let (width, height) = (width as usize, height as usize);
    let (luma_stride, blue_stride, red_stride) = picture.strides();
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let base = picture.y();
    let blue = picture.u();
    let red = picture.v();
    plane_bounds(width, height, luma_stride, base.len())
        .ok_or_else(|| "animated cover has an invalid luma plane".to_string())?;
    plane_bounds(chroma_width, chroma_height, blue_stride, blue.len())
        .ok_or_else(|| "animated cover has an invalid chroma plane".to_string())?;
    plane_bounds(chroma_width, chroma_height, red_stride, red.len())
        .ok_or_else(|| "animated cover has an invalid chroma plane".to_string())?;

    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let luma = &base[row * luma_stride..][..width];
        let chroma_row = row / 2;
        let blue_row = &blue[chroma_row * blue_stride..][..chroma_width];
        let red_row = &red[chroma_row * red_stride..][..chroma_width];
        for (column, light) in luma.iter().enumerate() {
            let chroma_column = column / 2;
            rgba.extend_from_slice(&yuv_to_rgba(
                *light,
                blue_row[chroma_column],
                red_row[chroma_column],
            ));
        }
    }
    Ok(Frame {
        width: width as u32,
        height: height as u32,
        rgba,
    })
}

/// Limited-range BT.709 YUV to straight sRGB RGBA.
fn yuv_to_rgba(light: u8, blue: u8, red: u8) -> [u8; 4] {
    let light = (i32::from(light) - 16) * 76_309 + 32_768;
    let (blue, red) = (i32::from(blue) - 128, i32::from(red) - 128);
    let byte = |value: i32| (value >> 16).clamp(0, 255) as u8;
    [
        byte(light + 117_489 * red),
        byte(light - 13_975 * blue - 34_925 * red),
        byte(light + 138_438 * blue),
        255,
    ]
}

/// Smoke-check helper for `--check-animated-cover-decoder`.
pub(super) fn check(video: &[u8]) -> bool {
    let Ok(film) = Film::parse(video) else {
        return false;
    };
    let gate = Arc::new(Gate::new(true));
    let got = Arc::new(AtomicBool::new(false));
    let shown = got.clone();
    let stop = gate.clone();
    let result = decode_pass(&film, &gate, Instant::now(), &move |_| {
        shown.store(true, Ordering::Release);
        stop.stop();
    });
    result.is_ok() && got.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNTHETIC: &[u8] = include_bytes!("../../tests/fixtures/motion_synthetic.mp4");
    const PROBE: &[u8] = include_bytes!("probe.mp4");
    const SPS_64: &[u8] = &[
        0x67, 0x42, 0xc0, 0x1e, 0xa6, 0x11, 0x10, 0x9b, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x00, 0x80, 0xf1, 0x62, 0xe1, 0x18,
    ];

    #[test]
    fn parses_and_decodes_a_synthetic_h264_mp4() {
        let film = Film::parse(SYNTHETIC).expect("synthetic fixture");
        assert_eq!(film.packets.len(), film.times.len());
        assert!(film.packets.len() >= 2);
        assert_eq!(film.times.first().copied(), Some(Duration::ZERO));
        assert!(film.times.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(film.length >= Duration::from_millis(500));

        let frames = film.decode_all().expect("decode synthetic fixture");
        assert!(frames.len() >= 2);
        for frame in &frames {
            assert_eq!((frame.width, frame.height), (64, 64));
            assert_eq!(frame.rgba.len(), 64 * 64 * 4);
            assert!(
                frame
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255)
            );
        }
        assert!(
            frames.first().unwrap().rgba != frames.last().unwrap().rgba,
            "the synthetic test pattern changes between frames"
        );
    }

    #[test]
    fn parses_and_decodes_the_fragmented_probe_with_re_mp4() {
        let mp4 = Mp4::read_bytes(PROBE).expect("re_mp4 parses probe.mp4");
        assert!(!mp4.moofs.is_empty());
        let track = mp4
            .tracks()
            .values()
            .find(|track| track.kind == Some(TrackKind::Video))
            .expect("probe video track");
        assert_eq!(track.samples.len(), 2);
        let film = Film::parse(PROBE).expect("fragmented probe.mp4");
        assert!(film.packets.len() >= 2);
        assert_eq!(film.times.first().copied(), Some(Duration::ZERO));
        let frames = film.decode_all().expect("decode fragmented probe");
        assert_eq!(frames.len(), 2);
        assert!(
            frames
                .iter()
                .all(|frame| (frame.width, frame.height) == (64, 64))
        );
        assert!(check(PROBE));
    }

    #[test]
    fn validates_avc1_and_sps_dimensions_before_decoding() {
        assert_eq!(sps_dimensions(SPS_64), Ok((64, 64)));
        assert!(validate_dimensions((64, 64), (64, 64)).is_ok());
        assert!(validate_dimensions((0, 0), (64, 64)).is_ok());
        assert!(validate_dimensions((4096, 64), (64, 64)).is_err());
        assert!(validate_dimensions((64, 64), (4096, 64)).is_err());
        assert!(validate_dimensions((64, 64), (128, 64)).is_err());
        assert!(validate_dimensions((0, 0), (MAX_WIDTH + 1, 64)).is_err());
        assert!(sps_dimensions(&[0x68, 0, 0]).is_err());
    }

    #[test]
    fn paced_run_loops_and_publishes_the_fixture() {
        let gate = Arc::new(Gate::new(true));
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let out = frames.clone();
        let stop = gate.clone();
        let (done, wait) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = run(SYNTHETIC.to_vec(), gate, move |frame| {
                let mut frames = out.lock().unwrap();
                frames.push((frame.width, frame.height, frame.rgba.len()));
                if frames.len() >= 2 {
                    stop.stop();
                }
            });
            let _ = done.send(result);
        });
        wait.recv_timeout(Duration::from_secs(5))
            .expect("decoder loop timed out")
            .expect("run fixture");
        drop(thread);
        let frames = frames.lock().unwrap();
        assert!(frames.len() >= 2);
        assert!(
            frames
                .iter()
                .all(|&(width, height, len)| { (width, height, len) == (64, 64, 64 * 64 * 4) })
        );
    }

    #[test]
    fn zero_picture_films_fail_instead_of_spinning() {
        let film = Film {
            packets: Vec::new(),
            times: Vec::new(),
            length: Duration::from_millis(10),
        };
        let gate = Arc::new(Gate::new(true));
        let error = play_film(&film, gate, |_| panic!("no frame expected")).unwrap_err();
        assert!(error.contains("no frames"));
    }

    #[test]
    fn rejects_empty_truncated_and_oversize_inputs() {
        assert!(Film::parse(&[]).is_err());
        assert!(Film::parse(b"this is not an MP4 file").is_err());
        assert!(Film::parse(&SYNTHETIC[..SYNTHETIC.len() / 2]).is_err());
        assert!(Film::parse(&vec![0u8; MAX_INPUT_BYTES + 1]).is_err());
        assert!(check_dimensions(0, 64).is_err());
        assert!(check_dimensions(MAX_WIDTH + 1, 64).is_err());
        assert!(check_dimensions(MAX_WIDTH, MAX_HEIGHT + 1).is_err());
        assert!(check_dimensions(3000, 3000).is_err());
        assert_eq!(check_dimensions(64, 64), Ok((64, 64)));
    }

    #[test]
    fn rejects_damaged_nal_lengths_without_oversized_growth() {
        let mut out = Vec::new();
        assert_eq!(
            with_start_codes(&[0, 2, 7, 8, 0, 1, 9], 2, &mut out),
            Some(())
        );
        assert_eq!(out, [0, 0, 0, 1, 7, 8, 0, 0, 0, 1, 9]);
        let mut out = Vec::new();
        assert_eq!(with_start_codes(&[0, 9, 1], 2, &mut out), None);
        let mut out = Vec::new();
        assert_eq!(with_start_codes(&[0, 0], 2, &mut out), None);
        // A length-prefix claiming almost all of the input must fail before allocation.
        let mut out = Vec::new();
        assert_eq!(
            with_start_codes(&[0xff, 0xff, 0xff, 0xff], 4, &mut out),
            None
        );
    }

    #[test]
    fn converts_high_definition_yuv_to_srgb() {
        assert_eq!(yuv_to_rgba(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(yuv_to_rgba(235, 128, 128), [255, 255, 255, 255]);
        let [red, green, blue, alpha] = yuv_to_rgba(63, 102, 240);
        assert!(red > 250 && green < 5 && blue < 5);
        assert_eq!(alpha, 255);
    }

    #[test]
    fn probe_accepts_the_synthetic_clip_and_rejects_garbage() {
        assert!(check(SYNTHETIC));
        assert!(!check(b"garbage"));
    }
    fn length_prefixed(nal: &[u8]) -> Vec<u8> {
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(nal);
        out
    }

    struct TestBits {
        bits: Vec<bool>,
    }

    impl TestBits {
        fn new() -> Self {
            Self { bits: Vec::new() }
        }
        fn put_bit(&mut self, bit: bool) {
            self.bits.push(bit);
        }
        fn put_bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.put_bit((value >> shift) & 1 == 1);
            }
        }
        fn put_ue(&mut self, value: u32) {
            let code = value + 1;
            let width = 32 - code.leading_zeros();
            for _ in 0..width - 1 {
                self.put_bit(false);
            }
            self.put_bits(code, width);
        }
        fn bytes(&mut self) -> Vec<u8> {
            self.put_bit(true);
            let mut out = vec![0u8; self.bits.len().div_ceil(8)];
            for (index, bit) in self.bits.iter().enumerate() {
                if *bit {
                    out[index / 8] |= 1 << (7 - index % 8);
                }
            }
            out
        }
    }

    fn baseline_sps(width_mbs_minus1: u32, height_map_minus1: u32) -> Vec<u8> {
        let mut bits = TestBits::new();
        bits.put_bits(66, 8);
        bits.put_bits(0, 8);
        bits.put_bits(30, 8);
        bits.put_ue(0);
        bits.put_ue(0);
        bits.put_ue(0);
        bits.put_ue(0);
        bits.put_ue(1);
        bits.put_bit(false);
        bits.put_ue(width_mbs_minus1);
        bits.put_ue(height_map_minus1);
        bits.put_bit(true);
        bits.put_bit(true);
        bits.put_bit(false);
        bits.put_bit(false);
        let mut sps = vec![0x67];
        sps.extend(bits.bytes());
        sps
    }

    #[test]
    fn rejects_in_band_sps_changes_and_oversized_in_band_sps() {
        let sps = baseline_sps(3, 3);
        assert_eq!(sps_dimensions(&sps), Ok((64, 64)));
        let prefixed = length_prefixed(&sps);
        assert!(validate_in_band_sps(&prefixed, 4, (64, 64), &[&sps]).is_ok());

        // Same dimensions, changed SPS parameters (constraints/level/profile) are rejected.
        let changed = baseline_sps(3, 3);
        let params_changed = length_prefixed(&SPS_64);
        assert!(
            validate_in_band_sps(&params_changed, 4, (64, 64), &[&changed]).is_err(),
            "an in-band SPS differing from AVC configuration must be rejected"
        );

        // Changed dimensions are rejected even when they fit the guard limits.
        let wider = length_prefixed(&baseline_sps(7, 3));
        assert!(validate_in_band_sps(&wider, 4, (64, 64), &[&SPS_64]).is_err());

        // Oversized in-band SPS is rejected before decoder allocation.
        let huge = length_prefixed(&baseline_sps(300, 3));
        assert!(validate_in_band_sps(&huge, 4, (64, 64), &[&SPS_64]).is_err());
    }
}
