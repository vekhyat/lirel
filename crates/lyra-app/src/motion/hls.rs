use crate::art;
use std::ops::Range;

pub(super) const MAX_FILM: u64 = 32 * 1024 * 1024;
const MAX_LIST: u64 = 1024 * 1024;

pub(super) fn download(
    master: &str,
    side: u32,
    active: impl Fn() -> bool,
) -> Result<Option<Vec<u8>>, ()> {
    let get = |url: &str, limit| {
        art::fetch_http_bytes(art::artwork_agent(), url, limit, |url| {
            active() && from_apple(url)
        })
    };
    let text = |url: &str| String::from_utf8(get(url, MAX_LIST)?).ok();
    let variants = text(master).ok_or(())?;
    let Some(variant) = pick(&variants, side) else {
        return Ok(None);
    };
    let list = art::resolve_redirect(master, variant).ok_or(())?;
    let parts = text(&list).ok_or(())?;
    let Some(uri) = file(&parts) else {
        return Ok(None);
    };
    let url = art::resolve_redirect(&list, uri).ok_or(())?;
    let mut film = get(&url, MAX_FILM).ok_or(())?;
    if film.get(4..8) != Some(b"ftyp") {
        return Err(());
    }
    stand_alone(&mut film, &parts);
    Ok(Some(film))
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
    while let Some(&[a, b, c, d, ref kind @ ..]) = film.get(at..at + 8) {
        let len = u32::from_be_bytes([a, b, c, d]) as usize;
        let (moof, moov) = (kind == b"moof", kind == b"moov");
        let Some(part) = film.get_mut(at..at + len).filter(|part| part.len() >= 8) else {
            return;
        };
        let number = |bytes: &[u8]| bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b));
        if moov && let Some([scale @ .., a, b, c, d]) = field(part, b"mvhd\0", 16..24) {
            let long = (secs * number(scale) as f64) as u32;
            [*a, *b, *c, *d] = long.to_be_bytes();
        }
        if moof && let Some(time) = field(part, b"tfdt\x01", 8..16) {
            let old = number(time);
            let new = old.saturating_sub(*start.get_or_insert(old));
            time.copy_from_slice(&new.to_be_bytes());
        }
        at += len;
    }
}

/// The `bytes` of `part` counted from where `name` is.
fn field<'a>(part: &'a mut [u8], name: &[u8], bytes: Range<usize>) -> Option<&'a mut [u8]> {
    let i = part.windows(name.len()).position(|w| w == name)?;
    part[i..].get_mut(bytes)
}

/// The one file all parts of a stream are in.
fn file(list: &str) -> Option<&str> {
    let map = list
        .lines()
        .find_map(|l| l.strip_prefix("#EXT-X-MAP:URI=\""))?;
    let uri = &map[..map.find('"')?];
    if uri.is_empty() || !list.lines().any(|l| l == uri) || list.contains("#EXT-X-KEY:") {
        return None;
    }
    list.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .all(|part| part == uri)
        .then_some(uri)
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
    fn a_film_in_several_files_is_left_out() {
        let list = |last: &str| {
            format!(
                "#EXTM3U\n#EXT-X-MAP:URI=\"a.mp4\",BYTERANGE=\"897@0\"\n#EXTINF:2.7,\t\n\
                 #EXT-X-BYTERANGE:5@897\na.mp4\n#EXTINF:2.7,\t\n{last}\n#EXT-X-ENDLIST\n"
            )
        };
        assert_eq!(file(&list("a.mp4")), Some("a.mp4"));
        assert_eq!(file(&list("b.mp4")), None);
        assert_eq!(file("#EXT-X-MAP:URI=\"a.mp4\""), None);
        assert_eq!(
            file(&format!("#EXT-X-KEY:METHOD=AES-128\n{}", list("a.mp4"))),
            None
        );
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
