use crate::art;

pub(super) const MAX_FILM: u64 = 32 * 1024 * 1024;
const MAX_LIST: u64 = 1024 * 1024;
const MAX_PARTS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    uri: String,
    /// Byte range within `uri`, as `(start, length)`.
    range: Option<(u64, u64)>,
}

#[derive(Default)]
struct Media {
    map: Option<Part>,
    parts: Vec<Part>,
}

pub(super) fn download(
    master: &str,
    side: u32,
    active: impl Fn() -> bool,
) -> Result<Option<Vec<u8>>, ()> {
    let fetch = |url: &str, range: Option<(u64, u64)>, limit: u64| {
        let allow = |url: &str| active() && from_apple(url);
        match range {
            Some((start, length)) => {
                art::fetch_http_range(art::artwork_agent(), url, start, length, MAX_FILM, allow)
            }
            None => art::fetch_http_bytes(art::artwork_agent(), url, limit, allow),
        }
    };
    let text = |url: &str| String::from_utf8(fetch(url, None, MAX_LIST)?).ok();
    let variants = text(master).ok_or(())?;
    let Some(variant) = pick(&variants, side) else {
        return Ok(None);
    };
    let list = art::resolve_redirect(master, variant).ok_or(())?;
    let parts = text(&list).ok_or(())?;
    let Some(media) = parse_media(&parts, &list) else {
        return Ok(None);
    };
    let mut film = if let Some(uri) = single_file(&media) {
        fetch(uri, None, MAX_FILM).ok_or(())?
    } else {
        let mut film = Vec::new();
        if let Some(map) = &media.map {
            let remaining = MAX_FILM.saturating_sub(film.len() as u64);
            let bytes = fetch_part(&fetch, map, remaining).ok_or(())?;
            film.extend_from_slice(&bytes);
        }
        for part in &media.parts {
            let remaining = MAX_FILM.saturating_sub(film.len() as u64);
            let bytes = fetch_part(&fetch, part, remaining).ok_or(())?;
            film.extend_from_slice(&bytes);
            if film.len() as u64 > MAX_FILM {
                return Err(());
            }
        }
        film
    };
    if film.get(4..8) != Some(b"ftyp") {
        return Err(());
    }
    stand_alone(&mut film, &parts);
    Ok(Some(film))
}

fn fetch_part(
    fetch: &impl Fn(&str, Option<(u64, u64)>, u64) -> Option<Vec<u8>>,
    part: &Part,
    remaining: u64,
) -> Option<Vec<u8>> {
    let bytes = match part.range {
        Some((start, length)) => {
            if length == 0 || length > remaining || start.checked_add(length)? > MAX_FILM {
                return None;
            }
            fetch(&part.uri, Some((start, length)), MAX_FILM)?
        }
        None => fetch(&part.uri, None, remaining)?,
    };
    (!bytes.is_empty() && bytes.len() as u64 <= remaining).then_some(bytes)
}

/// When the map and every segment live in one file, fetch that file once and let the MP4
/// parser walk its fragments directly.
fn single_file(media: &Media) -> Option<&str> {
    let uri = media.parts.first()?.uri.as_str();
    media
        .parts
        .iter()
        .all(|part| part.uri == uri)
        .then_some(())?;
    if let Some(map) = &media.map
        && map.uri != uri
    {
        return None;
    }
    Some(uri)
}

fn quoted_attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("{key}=\"");
    let start = attrs.find(&marker)? + marker.len();
    let end = attrs[start..].find('"')? + start;
    (!attrs[start..end].trim().is_empty()).then_some(&attrs[start..end])
}

fn byterange_value(raw: &str) -> Option<(Option<u64>, u64)> {
    let raw = raw.trim().trim_matches('"');
    let (length, offset) = match raw.split_once('@') {
        Some((length, offset)) => (length, Some(offset)),
        None => (raw, None),
    };
    let length = length.trim().parse::<u64>().ok()?;
    if length == 0 {
        return None;
    }
    let offset = match offset {
        Some(offset) => Some(offset.trim().parse::<u64>().ok()?),
        None => None,
    };
    Some((offset, length))
}

fn parse_media(list: &str, base: &str) -> Option<Media> {
    // Encrypted or protected HLS is never downloaded; METHOD=NONE is still clear.
    for line in list.lines() {
        let line = line.trim();
        if (line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:"))
            && !line.contains("METHOD=NONE")
        {
            return None;
        }
    }
    let mut media = Media::default();
    let mut pending: Option<(Option<u64>, u64)> = None;
    let mut last_range: Option<(String, u64)> = None;
    for raw in list.lines() {
        let line = raw.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = art::resolve_redirect(base, quoted_attr(attrs, "URI")?)?;
            let range = match quoted_attr(attrs, "BYTERANGE") {
                Some(value) => {
                    let (offset, length) = byterange_value(value)?;
                    let start = offset.unwrap_or(0);
                    let end = start.checked_add(length)?;
                    if end > MAX_FILM {
                        return None;
                    }
                    last_range = Some((uri.clone(), end));
                    Some((start, length))
                }
                None => None,
            };
            media.map = Some(Part { uri, range });
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending = Some(byterange_value(rest)?);
        } else if line.starts_with('#') || line.is_empty() {
            continue;
        } else {
            let uri = art::resolve_redirect(base, line)?;
            let range = if let Some((offset, length)) = pending.take() {
                let start = match offset {
                    Some(offset) => offset,
                    None => {
                        let (last_uri, last_end) = last_range.as_ref()?;
                        if last_uri != &uri {
                            return None;
                        }
                        *last_end
                    }
                };
                let end = start.checked_add(length)?;
                if end > MAX_FILM {
                    return None;
                }
                last_range = Some((uri.clone(), end));
                Some((start, length))
            } else {
                None
            };
            media.parts.push(Part { uri, range });
            if media.parts.len() > MAX_PARTS {
                return None;
            }
        }
    }
    (!media.parts.is_empty()).then_some(media)
}

fn from_apple(url: &str) -> bool {
    art::is_safe_https_url(url)
        && url
            .parse::<ureq::http::Uri>()
            .is_ok_and(|uri| uri.host().is_some_and(|host| host.ends_with(".apple.com")))
}

/// Use the median bitrate at the largest supported square SDR resolution within the cap.
fn pick(master: &str, side: u32) -> Option<&str> {
    let mut streams = Vec::new();
    let mut lines = master.lines();
    while let Some(line) = lines.next() {
        let Some(info) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        let uri = lines.next()?;
        // HDR colours look washed out in a window without it.
        if info.contains("VIDEO-RANGE=PQ") || info.contains("VIDEO-RANGE=HLG") {
            continue;
        }
        let field = |name| info.split(',').find_map(|f| f.strip_prefix(name));
        let Some((w, h)) = field("RESOLUTION=").and_then(|r| r.split_once('x')) else {
            continue;
        };
        if w == h
            && info.contains("\"avc1.")
            && let Ok(size) = w.parse::<u32>()
            && (1..=side).contains(&size)
        {
            let rate = field("AVERAGE-BANDWIDTH=").and_then(|r| r.parse::<u64>().ok());
            streams.push((size, rate, uri));
        }
    }
    let size = streams.iter().map(|s| s.0).max()?;
    streams.retain(|s| s.0 == size);
    streams.sort_unstable_by_key(|s| s.1);
    Some(streams[(streams.len() - 1) / 2].2)
}

/// Makes a stream's file play on its own. The clock of Apple's films starts at 10 s, and a player
/// would show the first picture that long each time round, so this moves every part (a `moof` box,
/// with its time in `tfdt`) to 0. How long the film is stands only in `list`, so it is put in `mvhd`.
fn stand_alone(film: &mut [u8], list: &str) {
    let secs = (list.lines())
        .filter_map(|l| {
            l.strip_prefix("#EXTINF:")?
                .split(',')
                .next()?
                .parse::<f64>()
                .ok()
        })
        .sum::<f64>();
    let mut start = None;
    let mut at = 0;
    while let Some(header) = film.get(at..at + 8) {
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = [header[4], header[5], header[6], header[7]];
        let (header_len, len) = if size32 == 1 {
            let Some(large) = film.get(at + 8..at + 16) else {
                return;
            };
            let size = u64::from_be_bytes([
                large[0], large[1], large[2], large[3], large[4], large[5], large[6], large[7],
            ]);
            let Ok(size) = usize::try_from(size) else {
                return;
            };
            (16, size)
        } else if size32 == 0 {
            (8, film.len() - at)
        } else {
            (8, size32 as usize)
        };
        if len < header_len || len > film.len() - at {
            return;
        }
        let part = &mut film[at..at + len];
        if kind == *b"moov" {
            patch_mvhd(part, secs);
        } else if kind == *b"moof" {
            patch_tfdts(part, &mut start);
        }
        at += len;
    }
}

fn patch_mvhd(part: &mut [u8], secs: f64) {
    let Some(i) = find(part, b"mvhd") else {
        return;
    };
    let version = part.get(i + 4).copied().unwrap_or(0);
    let number = |bytes: &[u8]| bytes.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b));
    if version == 1 {
        let Some(scale) = part.get(i + 24..i + 28) else {
            return;
        };
        let scale = number(scale).max(1);
        let long = (secs.max(0.0) * scale as f64) as u64;
        if let Some(duration) = part.get_mut(i + 28..i + 36) {
            duration.copy_from_slice(&long.to_be_bytes());
        }
    } else {
        let Some(scale) = part.get(i + 16..i + 20) else {
            return;
        };
        let scale = number(scale).max(1);
        let long = ((secs.max(0.0) * scale as f64) as u64).min(u64::from(u32::MAX)) as u32;
        if let Some(duration) = part.get_mut(i + 20..i + 24) {
            duration.copy_from_slice(&long.to_be_bytes());
        }
    }
}

fn patch_tfdts(moof: &mut [u8], start: &mut Option<u64>) {
    let mut at = 0;
    while let Some(offset) = find(&moof[at..], b"tfdt") {
        let i = at + offset;
        let Some(version) = moof.get(i + 4).copied() else {
            return;
        };
        if version == 1 {
            let Some(time) = moof.get_mut(i + 8..i + 16) else {
                return;
            };
            let old = time.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b));
            let new = old.saturating_sub(*start.get_or_insert(old));
            time.copy_from_slice(&new.to_be_bytes());
            at = i + 16;
        } else if version == 0 {
            let Some(time) = moof.get_mut(i + 8..i + 12) else {
                return;
            };
            let old = time.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b));
            let new = old.saturating_sub(*start.get_or_insert(old));
            time.copy_from_slice(&(new.min(u64::from(u32::MAX)) as u32).to_be_bytes());
            at = i + 12;
        } else {
            at = i + 4;
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=754,BANDWIDTH=9,CODECS=\"avc1.64001f\",RESOLUTION=486x486,VIDEO-RANGE=SDR\n486.m3u8\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=9856,CODECS=\"avc1.640020\",RESOLUTION=1080x1080\n1080-high.m3u8\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=3769,CODECS=\"avc1.640020\",RESOLUTION=1080x1080\n1080-low.m3u8\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=5018,CODECS=\"avc1.640020\",RESOLUTION=1080x1080\n1080-mid.m3u8\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2827,CODECS=\"hvc1.2.20000000.L123.B0\",RESOLUTION=1080x1080\n1080-hevc.m3u8\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=7035,CODECS=\"hvc1.2.20000000.H150.B0\",RESOLUTION=2160x2160\n2160.m3u8\n\
        #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=7035,CODECS=\"hvc1.2\",RESOLUTION=2160x2160,VIDEO-RANGE=PQ\nhdr.m3u8\n";

    #[test]
    fn a_film_is_as_sharp_as_the_setting_allows() {
        for (side, uri) in [
            (2160, "1080-mid.m3u8"),
            (1080, "1080-mid.m3u8"),
            (768, "486.m3u8"),
        ] {
            assert_eq!(pick(MASTER, side), Some(uri), "{side}");
        }
        assert_eq!(pick(MASTER, 100), None);
        assert_eq!(pick("#EXTM3U\n", 1080), None);
    }

    #[test]
    fn parses_single_file_fragmented_and_byte_range_playlists() {
        let base = "https://mvod.itunes.apple.com/cover/486.m3u8";
        let single = "#EXTM3U\n#EXT-X-MAP:URI=\"film.mp4\",BYTERANGE=\"897@0\"\n#EXTINF:2.7,\t\n\
            #EXT-X-BYTERANGE:5@897\nfilm.mp4\n#EXTINF:2.7,\t\nfilm.mp4\n#EXT-X-ENDLIST\n";
        let media = parse_media(single, base).expect("single file playlist");
        assert_eq!(
            single_file(&media),
            Some("https://mvod.itunes.apple.com/cover/film.mp4")
        );
        assert_eq!(media.parts[0].range, Some((897, 5)));
        assert_eq!(media.parts[1].range, None);

        let ranges = "#EXTM3U\n#EXT-X-MAP:URI=\"film.mp4\"\n#EXTINF:1,\n\
            #EXT-X-BYTERANGE:10@100\nfilm.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:20\nfilm.mp4\n";
        let media = parse_media(ranges, base).expect("implicit offset");
        assert_eq!(media.parts[1].range, Some((110, 20)));

        let multi = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\nseg-1.m4s\n\
            #EXTINF:1,\nseg-2.m4s\n#EXT-X-ENDLIST\n";
        let media = parse_media(multi, base).expect("separate init and segments");
        assert_eq!(
            media.map.as_ref().unwrap().uri,
            "https://mvod.itunes.apple.com/cover/init.mp4"
        );
        assert_eq!(media.parts.len(), 2);
        assert_eq!(
            media.parts[0].uri,
            "https://mvod.itunes.apple.com/cover/seg-1.m4s"
        );
        assert_eq!(single_file(&media), None);
    }

    #[test]
    fn refuses_encrypted_playlists_and_empty_ones() {
        assert!(
            parse_media(
                "#EXT-X-KEY:METHOD=AES-128\n#EXTINF:1,\na.mp4\n",
                "https://a/"
            )
            .is_none()
        );
        assert!(parse_media("#EXTM3U\n#EXT-X-ENDLIST\n", "https://a/").is_none());
    }

    #[test]
    fn a_film_starts_at_once_and_knows_its_end() {
        let part = |kind: &[u8], body: &[u8]| {
            [&(body.len() as u32 + 8).to_be_bytes(), kind, body].concat()
        };
        let film = |long: u32, times: [u64; 2]| {
            let head = [b"mvhd\0\0\0\0........\0\0\0\x1e", &long.to_be_bytes()[..]].concat();
            let [a, b] = times.map(|t| {
                part(
                    b"moof",
                    &[b"\0\0\0\x14tfdt\x01\0\0\0", &t.to_be_bytes()[..]].concat(),
                )
            });
            [
                part(b"moov", &head),
                a,
                part(b"mdat", b"x"),
                b,
                b"cut".to_vec(),
            ]
            .concat()
        };
        let mut moved = film(0, [300, 385]);
        stand_alone(&mut moved, "#EXTINF:2.8,\t\na.mp4\n#EXTINF:1.2,\t\na.mp4\n");
        assert_eq!(moved, film(120, [0, 85]));
        // Not a film at all.
        stand_alone(&mut [0; 9], "");
    }

    #[test]
    fn standalone_handles_version_zero_and_sixty_four_bit_boxes() {
        let moof_with_tfdt0 = |time: u32| {
            let tfdt = [
                &16u32.to_be_bytes()[..],
                b"tfdt",
                &[0u8; 4],
                &time.to_be_bytes()[..],
            ]
            .concat();
            [&(tfdt.len() as u32 + 8).to_be_bytes()[..], b"moof", &tfdt].concat()
        };
        let mut film = [moof_with_tfdt0(1200), moof_with_tfdt0(1385)].concat();
        let mut start = None;
        patch_tfdts(&mut film, &mut start);
        assert_eq!(start, Some(1200));
        assert_eq!(film, [moof_with_tfdt0(0), moof_with_tfdt0(185)].concat());

        // A mvhd v1 duration lives after the 64-bit timestamps.
        let mut mvhd = [
            &40u32.to_be_bytes()[..],
            b"mvhd",
            &[1u8, 0, 0, 0][..],
            &0u64.to_be_bytes()[..],
            &0u64.to_be_bytes()[..],
            &30u32.to_be_bytes()[..],
            &0u64.to_be_bytes()[..],
        ]
        .concat();
        patch_mvhd(&mut mvhd, 4.0);
        assert_eq!(u64::from_be_bytes(mvhd[32..40].try_into().unwrap()), 120);
    }

    #[test]
    fn films_come_from_apple_only() {
        assert!(from_apple("https://mvod.itunes.apple.com/a/b.m3u8"));
        for url in [
            "http://mvod.itunes.apple.com/a",
            "https://apple.com.example.org/a",
            "https://notapple.com/a",
            "file:///etc/passwd",
        ] {
            assert!(!from_apple(url), "{url}");
        }
    }
}
