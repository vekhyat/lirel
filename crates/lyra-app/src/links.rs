//! Validated Apple Music links and their Apple-specific URL rules.
//!
//! These links come from outside the app: launch arguments, the single-instance IPC
//! channel, or a browser. Keep parsing strict and side-effect free; callers only ever
//! receive typed destinations, never raw URLs to log or hand to a browser.

use url::Url;

/// Argument schemes Rune's single-instance forwarding must recognise. `https` is here
/// only so `--open https://music.apple.com/...` is handed to the running instance; it is
/// never registered as a system-wide handler.
pub(crate) const URL_SCHEMES: [&str; 5] = ["https", "music", "musics", "itms", "itmss"];

const MAX_LINK_LEN: usize = 2048;
const MAX_NUMERIC_ID_LEN: usize = 20;
const MAX_PLAYLIST_ID_LEN: usize = 80;
const MAX_QUERY_VALUE_LEN: usize = 128;

/// Apple Music hosts accepted for direct links and the music-video validator.
const APPLE_HOSTS: [&str; 6] = [
    "music.apple.com",
    "geo.music.apple.com",
    "embed.music.apple.com",
    "beta.music.apple.com",
    "itunes.apple.com",
    "geo.itunes.apple.com",
];

/// A destination in this app. Only catalog resources are routable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AppleMusicLink {
    Album { id: String, song: Option<String> },
    Song(String),
    Artist(String),
    Playlist(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkError {
    Invalid,
    Unsupported,
}

enum Parsed {
    Deep(AppleMusicLink),
    MusicVideo(String),
}

/// Parses a link that should open a page in the app. Music-video links are valid Apple
/// URLs but deliberately not routed here; the browser opener is a separate path.
pub(crate) fn parse_deep_link(raw: &str) -> Result<AppleMusicLink, LinkError> {
    match parse_raw(raw) {
        Some(Parsed::Deep(link)) => Ok(link),
        Some(Parsed::MusicVideo(_)) => Err(LinkError::Unsupported),
        None => Err(LinkError::Invalid),
    }
}

/// Validates an explicit HTTPS Apple Music music-video browser URL. No other kind,
/// scheme, query or host is accepted.
pub(crate) fn validate_music_video_url(raw: &str) -> Result<&str, &'static str> {
    if !raw.starts_with("https://") {
        return Err("only https:// Apple Music music-video links are allowed");
    }
    match parse_raw(raw) {
        Some(Parsed::MusicVideo(_)) => Ok(raw),
        _ => Err("not an Apple Music music-video link"),
    }
}

/// A numeric catalog id for a music-video URL builder. Library ids are rejected.
pub(crate) fn catalog_numeric_id(raw: &str) -> Option<String> {
    strict_numeric_id(raw.trim())
}

fn parse_raw(raw: &str) -> Option<Parsed> {
    let (is_https, rest) = split_and_validate(raw)?;
    let normalized = if is_https {
        raw.to_owned()
    } else {
        format!("https:{rest}")
    };
    let url = Url::parse(&normalized).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    if !APPLE_HOSTS.contains(&host) {
        return None;
    }

    let parts = decode_path(url.path())?;
    let mut at = 0;
    if parts.first().is_some_and(|(raw, decoded)| {
        raw.len() == 2
            && raw.bytes().all(|byte| byte.is_ascii_alphabetic())
            && *raw == decoded.as_str()
    }) {
        at = 1;
    }
    let (kind_raw, kind_decoded) = parts.get(at)?;
    if *kind_raw != kind_decoded.as_str() {
        return None;
    }
    let kind = *kind_raw;
    let tail = &parts[at + 1..];
    if tail.is_empty() || tail.len() > 2 {
        return None;
    }
    let id_raw = tail.last()?.0;
    let id = match kind {
        "album" | "song" | "artist" => numeric_id(id_raw)?,
        "music-video" => strict_numeric_id(id_raw)?,
        "playlist" => playlist_id(id_raw)?,
        _ => return None,
    };

    let mut linked_song = None;
    if let Some(query) = url.query() {
        if kind == "music-video" {
            return None;
        }
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "i" => {
                    if kind != "album" || linked_song.is_some() {
                        return None;
                    }
                    linked_song = Some(strict_numeric_id(value.as_ref())?);
                }
                "l" => {
                    let value = value.as_ref();
                    if value.is_empty()
                        || value.len() > 16
                        || !value.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
                        })
                    {
                        return None;
                    }
                }
                "app" | "mt" | "at" | "ct" | "itsct" | "itscg" | "ls" | "uo" | "ign-mpt" => {
                    let value = value.as_ref();
                    if value.len() > MAX_QUERY_VALUE_LEN || value.chars().any(char::is_control) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    // Validate raw query escapes too; `Url::query_pairs` is lenient about a stray `%`.
    if let Some(query) = url.query() {
        valid_percent_escapes(query)?;
    }

    match kind {
        "album" => Some(Parsed::Deep(AppleMusicLink::Album {
            id,
            song: linked_song,
        })),
        "song" => Some(Parsed::Deep(AppleMusicLink::Song(id))),
        "artist" => Some(Parsed::Deep(AppleMusicLink::Artist(id))),
        "playlist" => Some(Parsed::Deep(AppleMusicLink::Playlist(id))),
        "music-video" => Some(Parsed::MusicVideo(id)),
        _ => None,
    }
}

/// Returns `(is_https, rest-after-colon)` after rejecting ambiguous authorities,
/// unsupported schemes, traversal-shaped raw paths, and malformed percent escapes before
/// the URL parser can normalise them away.
fn split_and_validate(raw: &str) -> Option<(bool, &str)> {
    if raw.is_empty() || raw.len() > MAX_LINK_LEN || !raw.is_ascii() {
        return None;
    }
    if raw
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\' || byte == b'#')
    {
        return None;
    }
    let (scheme, rest) = raw.split_once(':')?;
    // URL schemes are lower-case in the links Apple publishes. Require the exact spelling
    // rather than case-folding, so mixed-case lookalikes never reach the URL parser.
    let is_https = match scheme {
        "https" => true,
        "music" | "musics" | "itms" | "itmss" => false,
        _ => return None,
    };
    let body = rest.strip_prefix("//")?;
    let authority_end = body.find(['/', '?']).unwrap_or(body.len());
    let authority = &body[..authority_end];
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains(':')
        || authority.contains('%')
    {
        return None;
    }
    let path_and_query = &body[authority_end..];
    let path_end = path_and_query.find('?').unwrap_or(path_and_query.len());
    let raw_path = &path_and_query[..path_end];
    decode_path(raw_path)?;
    if let Some(query) = path_and_query.get(path_end + 1..) {
        valid_percent_escapes(query)?;
    }
    Some((is_https, rest))
}

/// Splits and percent-decodes a path without any URL normalisation. Raw `.`/`..` and
/// their encoded forms, empty segments, encoded separators, controls and double-encoded
/// percent signs are all rejected.
fn decode_path<'a>(raw_path: &'a str) -> Option<Vec<(&'a str, String)>> {
    let mut body = raw_path.strip_prefix('/')?;
    if let Some(stripped) = body.strip_suffix('/') {
        body = stripped;
    }
    if body.is_empty() || body.contains("//") {
        return None;
    }
    let mut parts = Vec::new();
    for raw in body.split('/') {
        if raw.is_empty() {
            return None;
        }
        let decoded = decode_segment(raw)?;
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.contains('%')
            || decoded.chars().any(char::is_control)
        {
            return None;
        }
        parts.push((raw, decoded));
    }
    Some(parts)
}

fn decode_segment(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let high = hex(bytes.get(index + 1).copied()?)?;
            let low = hex(bytes.get(index + 2).copied()?)?;
            let value = (high << 4) | low;
            if value == 0
                || value < 0x20
                || value == 0x7f
                || value == b'/'
                || value == b'\\'
                || value == b'%'
            {
                return None;
            }
            out.push(value);
            index += 3;
        } else {
            if !(0x21..=0x7e).contains(&byte) {
                return None;
            }
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn valid_percent_escapes(text: &str) -> Option<()> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            hex(*bytes.get(index + 1)?)?;
            hex(*bytes.get(index + 2)?)?;
            index += 3;
        } else {
            index += 1;
        }
    }
    Some(())
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn numeric_id(raw: &str) -> Option<String> {
    let digits = raw.strip_prefix("id").unwrap_or(raw);
    strict_numeric_id(digits)
}

fn strict_numeric_id(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > MAX_NUMERIC_ID_LEN
        || !raw.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(raw.to_string())
}

fn playlist_id(raw: &str) -> Option<String> {
    if raw.len() <= 3
        || raw.len() > MAX_PLAYLIST_ID_LEN
        || !raw.starts_with("pl.")
        || raw.contains("..")
        || !raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: &str, song: Option<&str>) -> AppleMusicLink {
        AppleMusicLink::Album {
            id: id.into(),
            song: song.map(Into::into),
        }
    }

    #[test]
    fn supported_apple_links_route_to_catalog_pages() {
        let parse = parse_deep_link;
        assert_eq!(
            parse("https://music.apple.com/us/album/1989/1440935467?i=1440935470&l=en-GB"),
            Ok(album("1440935467", Some("1440935470")))
        );
        assert_eq!(
            parse("https://geo.music.apple.com/album/1440935467"),
            Ok(album("1440935467", None))
        );
        assert_eq!(
            parse("music://music.apple.com/gb/song/hello/123"),
            Ok(AppleMusicLink::Song("123".into()))
        );
        assert_eq!(
            parse("musics://itunes.apple.com/us/album/name/id12?app=music&mt=1"),
            Ok(album("12", None))
        );
        assert_eq!(
            parse("itms://itunes.apple.com/us/artist/name/id456"),
            Ok(AppleMusicLink::Artist("456".into()))
        );
        assert_eq!(
            parse("itmss://music.apple.com/in/playlist/mix/pl.abc-123_X?uo=4"),
            Ok(AppleMusicLink::Playlist("pl.abc-123_X".into()))
        );
        assert_eq!(
            parse("https://embed.music.apple.com/us/song/123/"),
            Ok(AppleMusicLink::Song("123".into()))
        );
    }

    #[test]
    fn music_video_links_are_validated_but_not_routed_in_app() {
        assert_eq!(
            parse_deep_link("https://music.apple.com/us/music-video/shake/9"),
            Err(LinkError::Unsupported)
        );
        let url = "https://music.apple.com/us/music-video/shake-it-off/9";
        assert_eq!(validate_music_video_url(url), Ok(url));
        for bad in [
            "http://music.apple.com/us/music-video/shake/9",
            "https://music.apple.com/us/music-video/shake/9?i=1",
            "https://music.apple.com/us/music-video/shake/9#x",
            "https://music.apple.com/us/music-video/shake/9/extra",
            "https://music.apple.com/us/music-video/i.9",
            "https://music.apple.com/us/music-video/id9",
            "https://music.apple.com/us/album/shake/9",
            "https://music.apple.com/us/music-video/shake/id9",
            "https://music.apple.com/us/music-video/shake/9%2f..",
            "https://music.apple.com/us/music-video/../9",
            "https://music.apple.com/us/music-video/%2e%2e/9",
            "https://music.apple.com/us/music-video/shake/9?l=en",
        ] {
            assert!(validate_music_video_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hostile_urls_and_lookalike_hosts_are_rejected() {
        let bad = [
            "",
            " https://music.apple.com/us/album/x/1",
            "https://music.apple.com/us/album/x/1 ",
            "https://music.apple.com/us/album/x/1\n",
            "https://music.apple.com/us/album/x/1\r\n",
            "https://music.apple.com/us/album/x/1\0",
            "https://music.apple.com/us/album/x/1#fragment",
            "http://music.apple.com/us/album/x/1",
            "HTTPS://music.apple.com/us/album/x/1",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "ftp://music.apple.com/us/album/x/1",
            "https://music.apple.com.evil.example/us/album/x/1",
            "https://music.apple.com.example.org/us/album/x/1",
            "https://evil.example/music.apple.com/us/album/x/1",
            "https://music.apple.com.:443/us/album/x/1",
            "https://music.apple.com:443/us/album/x/1",
            "https://user:pass@music.apple.com/us/album/x/1",
            "https://music.apple.com@evil.example/us/album/x/1",
            "https://music.apple.com\\@evil.example/us/album/x/1",
            "https://music.apple.com%2eevil.example/us/album/x/1",
            "https:///us/album/x/1",
            "music:/music.apple.com/us/album/x/1",
            "music:music.apple.com/us/album/x/1",
            "music://music.apple.com.evil.example/us/album/x/1",
            "https://music.apple.com/us/album/x/1/extra",
            "https://music.apple.com/us/album//x/1",
            "https://music.apple.com/us/album/./x/1",
            "https://music.apple.com/us/album/../1",
            "https://music.apple.com/us/album/%2e%2e/1",
            "https://music.apple.com/us/album/%2E%2E/1",
            "https://music.apple.com/us/album/x/..%2f..%2fme",
            "https://music.apple.com/us/album/x/1%2f..",
            "https://music.apple.com/us/album/x/%2f",
            "https://music.apple.com/us/album/x/%5c1",
            "https://music.apple.com/us/album/x/%00",
            "https://music.apple.com/us/album/x/%252e%252e",
            "https://music.apple.com/us/album/x/%",
            "https://music.apple.com/us/album/x/%zz",
            "https://music.apple.com/us/album/i.abc",
            "https://music.apple.com/us/album/l.abc",
            "https://music.apple.com/us/song/i.abc",
            "https://music.apple.com/us/artist/r.abc",
            "https://music.apple.com/us/playlist/mine/p.abc",
            "https://music.apple.com/us/playlist/mine/pl.",
            "https://music.apple.com/us/playlist/mine/pl.a..b",
            "https://music.apple.com/us/playlist/mine/pl.a%2fb",
            "https://music.apple.com/us/album/x/1?i=../../me",
            "https://music.apple.com/us/album/x/1?i=123&i=456",
            "https://music.apple.com/us/song/x/1?i=123",
            "https://music.apple.com/us/album/x/1?unknown=1",
            "https://music.apple.com/us/album/x/1?i=1%0a",
            "https://music.apple.com/us/album/x/1?l=en%2f..",
            "https://music.apple.com/us/album/x/123456789012345678901",
            "https://music.apple.com/us/%61lbum/x/1",
            "https://music.apple.com/us/album/x/123456789012345678901234567890123456789012345678901234567890123456789012345678901",
        ];
        for link in bad {
            assert_eq!(parse_deep_link(link), Err(LinkError::Invalid), "{link}");
        }
        let too_long = format!(
            "https://music.apple.com/us/album/x/1?at={}",
            "a".repeat(MAX_LINK_LEN)
        );
        assert_eq!(parse_deep_link(&too_long), Err(LinkError::Invalid));
    }

    #[test]
    fn mixed_case_schemes_are_rejected_by_both_link_handlers() {
        for link in [
            "HTTPS://music.apple.com/us/album/1989/1440935467",
            "Https://music.apple.com/us/album/1989/1440935467",
            "hTtPs://music.apple.com/us/song/hello/123",
            "MUSIC://music.apple.com/us/song/hello/123",
            "Music://music.apple.com/us/song/hello/123",
            "MUSICS://music.apple.com/us/album/1989/1440935467",
            "ITMS://itunes.apple.com/us/artist/name/id456",
            "ItMs://itunes.apple.com/us/artist/name/id456",
            "ITMSS://music.apple.com/in/playlist/mix/pl.abc-123_X",
        ] {
            assert_eq!(
                parse_deep_link(link),
                Err(LinkError::Invalid),
                "mixed-case scheme must be invalid: {link}"
            );
        }
        for url in [
            "HTTPS://music.apple.com/us/music-video/shake-it-off/9",
            "Https://music.apple.com/us/music-video/shake-it-off/9",
            "hTtPs://music.apple.com/us/music-video/shake-it-off/9",
        ] {
            assert!(
                validate_music_video_url(url).is_err(),
                "music-video validator must require lower-case https://: {url}"
            );
        }
        let good = "https://music.apple.com/us/music-video/shake-it-off/9";
        assert_eq!(validate_music_video_url(good), Ok(good));
        assert_eq!(
            parse_deep_link(good),
            Err(LinkError::Unsupported),
            "lower-case music video remains a valid Apple link"
        );
    }

    #[test]
    fn percent_decoding_accepts_utf8_slugs_but_not_separators_or_dots() {
        assert_eq!(
            parse_deep_link("https://music.apple.com/jp/album/%E5%A4%9C%E3%81%AB%E9%A7%86/1"),
            Ok(album("1", None))
        );
        assert_eq!(
            parse_deep_link("https://music.apple.com/us/album/hello%20world/1"),
            Ok(album("1", None))
        );
        for bad in [
            "https://music.apple.com/us/album/%2e/1",
            "https://music.apple.com/us/album/a%2fb/1",
            "https://music.apple.com/us/album/a%5cb/1",
            "https://music.apple.com/us/album/a%252fb/1",
        ] {
            assert_eq!(parse_deep_link(bad), Err(LinkError::Invalid), "{bad}");
        }
    }

    #[test]
    fn argument_scheme_policy_includes_https_only_for_open_forwarding() {
        assert!(URL_SCHEMES.contains(&"https"));
        for scheme in ["music", "musics", "itms", "itmss"] {
            assert!(URL_SCHEMES.contains(&scheme));
        }
        assert_eq!(URL_SCHEMES.len(), 5);
    }
}

#[cfg(test)]
mod packaging_tests {
    const DESKTOP: &str = include_str!("../../../packaging/lyra.desktop");
    const INSTALLER: &str = include_str!("../../../scripts/install-lyra.sh");
    const WINDOWS_ISS: &str = include_str!("../../../packaging/windows/lyra.iss");
    const MAIN: &str = include_str!("main.rs");

    #[test]
    fn desktop_entry_declares_apple_scheme_handlers_without_https() {
        let mime = DESKTOP
            .lines()
            .find(|line| line.starts_with("MimeType="))
            .expect("desktop entry MimeType");
        for scheme in ["music", "musics", "itms", "itmss"] {
            assert!(
                mime.contains(&format!("x-scheme-handler/{scheme};")),
                "{mime}"
            );
        }
        assert!(!DESKTOP.contains("x-scheme-handler/https"));
        assert!(DESKTOP.lines().any(|line| line == "Exec=lyra-desktop %U"));
    }

    #[test]
    fn linux_installer_refreshes_mime_cache_and_never_forces_a_default() {
        assert!(!INSTALLER.contains("xdg-mime default"));
        assert!(!INSTALLER.contains("gio mime"));
        assert!(INSTALLER.contains("update-desktop-database"));
        assert!(INSTALLER.contains("rm -f -- \"$apps/lyra.desktop\""));
    }

    #[test]
    fn windows_installer_registers_apple_capabilities_and_removes_them() {
        assert!(WINDOWS_ISS.contains(r#"Subkey: "Software\Classes\Lirel.AppleMusic""#));
        assert!(WINDOWS_ISS.contains("URL Protocol"));
        assert!(WINDOWS_ISS.contains("--open"));
        assert!(WINDOWS_ISS.contains("%1"));
        for scheme in ["music", "musics", "itms", "itmss"] {
            assert!(
                WINDOWS_ISS.contains(&format!(
                    r#"ValueName: "{scheme}"; ValueData: "Lirel.AppleMusic""#
                )),
                "{scheme}"
            );
        }
        assert!(!WINDOWS_ISS.contains(r#"ValueName: "https""#));
        assert!(!WINDOWS_ISS.contains(r#"Software\Classes\https"#));
        assert!(WINDOWS_ISS.contains("Software\\Lirel\\Capabilities"));
        assert!(WINDOWS_ISS.contains("RegisteredApplications"));
        assert!(WINDOWS_ISS.contains("uninsdeletekey"));
        assert!(WINDOWS_ISS.contains("uninsdeletevalue"));
    }

    #[test]
    fn main_installs_rune_url_filtering_and_hook_before_single_instance() {
        let schemes = MAIN
            .find("rune::url_schemes(links::URL_SCHEMES)")
            .expect("url_schemes call");
        let single = MAIN
            .find("!rune::single_instance")
            .expect("single_instance call");
        assert!(schemes < single, "url_schemes must precede single_instance");
        assert!(MAIN.contains(".on_open_url(app::on_open_url)"));
    }
}
