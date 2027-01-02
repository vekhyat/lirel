//! music.apple.com links for Share / Copy Link.
//!
//! `https://music.apple.com/{storefront}/{album|song|artist|playlist|music-video}/{slug?}/{id}`
//! Album tracks use `album/{slug?}/{albumId}?i={songId}`. The slug is optional;
//! Apple resolves the id either way.

/// Validates an external URL before handing it to the OS URL opener (`xdg-open` / portal).
///
/// Only lowercase `https://` URLs with a valid non-empty host, no userinfo (`@`), no
/// backslashes, and no control characters or whitespace are accepted.
pub fn validate_external_url(url: &str) -> Result<&str, &'static str> {
    const MAX_URL_LEN: usize = 2048;
    if url.is_empty() || url.len() > MAX_URL_LEN {
        return Err("URL is empty or too long");
    }
    if url.starts_with('-') {
        return Err("URL must not start with '-'");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL contains control characters or whitespace");
    }
    if url.contains('\\') {
        return Err("URL contains a backslash");
    }
    if !url.starts_with("https://") {
        return Err("only https:// URLs are allowed");
    }
    let uri = url
        .parse::<ureq::http::Uri>()
        .map_err(|_| "URL is malformed")?;
    if uri.scheme_str() != Some("https") {
        return Err("only https:// URLs are allowed");
    }
    let authority = uri.authority().ok_or("URL is missing a host")?;
    if authority.as_str().contains('@') {
        return Err("URL must not contain userinfo");
    }
    let host = authority.host();
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.starts_with('-') {
        return Err("URL has an invalid host");
    }
    Ok(url)
}

/// Opens `url` in the system browser only after validating it against [`validate_external_url`].
pub fn safe_open_url(tx: &mut rune::Tx, url: &str) -> Result<(), &'static str> {
    let valid = match validate_external_url(url) {
        Ok(valid) => valid,
        Err(reason) => {
            log::warn!("refused to open external URL: {reason}");
            return Err(reason);
        }
    };
    let _ = tx.open_url(valid);
    Ok(())
}

/// Two-letter storefront, or `us` when the account has not reported one.
pub fn storefront(raw: &str) -> String {
    let code = raw.trim().to_ascii_lowercase();
    if code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_lowercase()) {
        code
    } else {
        "us".into()
    }
}

/// `Midnight Arcade` → `midnight-arcade`. Empty when the title has no letters or digits.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut hyphen = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            hyphen = false;
        } else if !hyphen && !out.is_empty() {
            out.push('-');
            hyphen = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

pub fn album_link(storefront_raw: &str, id: &str, title: &str) -> Option<String> {
    resource_link(storefront_raw, "album", id, title)
}

pub fn artist_link(storefront_raw: &str, id: &str, name: &str) -> Option<String> {
    resource_link(storefront_raw, "artist", id, name)
}

pub fn playlist_link(storefront_raw: &str, id: &str, title: &str) -> Option<String> {
    resource_link(storefront_raw, "playlist", id, title)
}

/// An explicit, validated HTTPS `music.apple.com` music-video URL.
///
/// This is the only browser URL built for music videos: the catalog id must be a public
/// numeric id (library `i.` ids are rejected) and the result must pass
/// [`crate::links::validate_music_video_url`].
pub fn music_video_link(storefront_raw: &str, id: &str, title: &str) -> Option<String> {
    let id = crate::links::catalog_numeric_id(id)?;
    let mut url = format!(
        "https://music.apple.com/{}/music-video/",
        storefront(storefront_raw)
    );
    let slug = slug(title);
    if !slug.is_empty() {
        url.push_str(&slug);
        url.push('/');
    }
    url.push_str(&encode_segment(&id));
    crate::links::validate_music_video_url(&url).ok()?;
    Some(url)
}

/// Validates an external Apple Music music-video link before it reaches the browser
/// opener. Generic HTTPS validation in [`validate_external_url`] is unchanged.
pub fn validate_music_video_url(url: &str) -> Result<&str, &'static str> {
    crate::links::validate_music_video_url(url)
}

/// Both the Apple-only music-video rule and the generic browser-opener rule. The final
/// open path for queued music-video actions uses this, not the generic HTTPS validator.
pub fn validate_music_video_external_url(url: &str) -> Result<&str, &'static str> {
    let apple = validate_music_video_url(url)?;
    validate_external_url(apple)
}

/// Opens a validated Apple Music music-video URL in the system browser. Any other URL,
/// including another HTTPS host or a non-video Apple Music page, is refused.
pub fn safe_open_music_video_url(tx: &mut rune::Tx, url: &str) -> Result<(), &'static str> {
    let valid = match validate_music_video_external_url(url) {
        Ok(valid) => valid,
        Err(reason) => {
            log::warn!("refused to open music-video URL: {reason}");
            return Err(reason);
        }
    };
    let _ = tx.open_url(valid);
    Ok(())
}

/// A song, or a music video when `music_video` is set.
///
/// A song that belongs to an album uses the album URL with `?i={songId}`.
/// A music video uses `music-video/{id}` even when it also names an album.
pub fn song_link(
    storefront_raw: &str,
    song_id: &str,
    song_title: &str,
    album_id: Option<&str>,
    album_title: &str,
    music_video: bool,
) -> Option<String> {
    let song_id = song_id.trim();
    if song_id.is_empty() {
        return None;
    }
    if music_video {
        return music_video_link(storefront_raw, song_id, song_title);
    }
    if let Some(album_id) = album_id.map(str::trim).filter(|id| is_public(id)) {
        let slug_source = if album_title.trim().is_empty() {
            song_title
        } else {
            album_title
        };
        let mut url = resource_link(storefront_raw, "album", album_id, slug_source)?;
        url.push_str("?i=");
        url.push_str(&encode_segment(song_id));
        return Some(url);
    }
    resource_link(storefront_raw, "song", song_id, song_title)
}

/// False for what exists only in one account's library: `i.` songs, `l.` albums, `p.` playlists
/// and `r.` artists. Apple's own playlists start with `pl.`.
fn is_public(id: &str) -> bool {
    !id.is_empty()
        && !["i.", "l.", "p.", "r."]
            .iter()
            .any(|own| id.starts_with(own))
}

fn resource_link(storefront_raw: &str, kind: &str, id: &str, title: &str) -> Option<String> {
    let id = id.trim();
    if !is_public(id) {
        return None;
    }
    let mut url = format!(
        "https://music.apple.com/{}/{kind}/",
        storefront(storefront_raw)
    );
    let slug = slug(title);
    if !slug.is_empty() {
        url.push_str(&slug);
        url.push('/');
    }
    url.push_str(&encode_segment(id));
    Some(url)
}

fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_only_one_account_has_gets_no_link() {
        assert_eq!(playlist_link("us", "p.abc", "Mine"), None);
        assert_eq!(album_link("us", "l.abc", "Upload"), None);
        assert!(playlist_link("us", "pl.abc", "Apple's").is_some());
        let song = song_link("us", "9", "Signal", Some("l.abc"), "Upload", false);
        assert_eq!(
            song.as_deref(),
            Some("https://music.apple.com/us/song/signal/9")
        );
    }

    #[test]
    fn links_cover_each_kind_and_album_tracks_use_the_song_query() {
        assert_eq!(
            album_link("us", "1440935467", "1989 (Deluxe)").as_deref(),
            Some("https://music.apple.com/us/album/1989-deluxe/1440935467")
        );
        assert_eq!(
            song_link(
                "GB",
                "1440935470",
                "Blank Space",
                Some("1440935467"),
                "1989",
                false
            )
            .as_deref(),
            Some("https://music.apple.com/gb/album/1989/1440935467?i=1440935470")
        );
        assert_eq!(
            song_link("us", "1", "Signal", None, "", false).as_deref(),
            Some("https://music.apple.com/us/song/signal/1")
        );
        assert_eq!(
            song_link("us", "9", "Shake It Off", Some("144"), "1989", true).as_deref(),
            Some("https://music.apple.com/us/music-video/shake-it-off/9")
        );
        assert_eq!(
            artist_link("", "159260351", "Taylor Swift").as_deref(),
            Some("https://music.apple.com/us/artist/taylor-swift/159260351")
        );
        assert_eq!(
            playlist_link("in", "pl.abc", "Today's Hits").as_deref(),
            Some("https://music.apple.com/in/playlist/today-s-hits/pl.abc")
        );
    }

    #[test]
    fn music_video_links_are_explicit_and_https_validated() {
        let url = music_video_link("us", "9", "Shake It Off").expect("music video link");
        assert_eq!(url, "https://music.apple.com/us/music-video/shake-it-off/9");
        assert_eq!(validate_music_video_url(&url), Ok(url.as_str()));
        assert_eq!(
            song_link("GB", "9", "Shake It Off", Some("144"), "1989", true).as_deref(),
            Some("https://music.apple.com/gb/music-video/shake-it-off/9")
        );
        assert_eq!(
            music_video_link("", " 9 ", "  ").as_deref(),
            Some("https://music.apple.com/us/music-video/9")
        );
        // Library-only ids and non-numeric junk have no explicit public video URL.
        for bad in ["i.9", "l.9", "p.9", "r.9", "", "  ", "9&x", "../9", "id9"] {
            assert_eq!(music_video_link("us", bad, "Video"), None, "{bad}");
        }
        for bad in [
            "http://music.apple.com/us/music-video/shake-it-off/9",
            "https://example.test/us/music-video/shake-it-off/9",
            "https://music.apple.com/us/album/1989/144?i=9",
            "https://music.apple.com/us/music-video/shake-it-off/9?i=1",
            "https://music.apple.com/us/music-video/shake-it-off/i.9",
            "https://music.apple.com/us/music-video/../9",
            "https://user@music.apple.com/us/music-video/shake-it-off/9",
        ] {
            assert!(validate_music_video_url(bad).is_err(), "{bad}");
        }
        // The generic external URL validator stays permissive about non-Apple HTTPS hosts.
        assert!(validate_external_url("https://example.test/video").is_ok());
        for bad in [
            "https://example.test/us/music-video/shake-it-off/9",
            "http://music.apple.com/us/music-video/shake-it-off/9",
            "HTTPS://music.apple.com/us/music-video/shake-it-off/9",
            "https://music.apple.com/us/music-video/shake-it-off/i.9",
            "https://music.apple.com/us/music-video/shake-it-off/9?i=1",
            "https://music.apple.com/us/album/1989/144",
            "https://user@music.apple.com/us/music-video/shake-it-off/9",
        ] {
            assert!(
                validate_music_video_external_url(bad).is_err(),
                "final music-video open path must reject {bad}"
            );
            let mut tx = rune::Tx::default();
            assert!(safe_open_music_video_url(&mut tx, bad).is_err(), "{bad}");
        }
        assert_eq!(
            song_link("us", "9", "Signal", Some("1"), "Album", false).as_deref(),
            Some("https://music.apple.com/us/album/album/1?i=9")
        );
    }

    #[test]
    fn slug_is_optional_and_blank_ids_are_rejected() {
        assert_eq!(
            album_link("us", "1440935467", "  ").as_deref(),
            Some("https://music.apple.com/us/album/1440935467")
        );
        assert_eq!(slug("  ---  "), "");
        assert_eq!(slug("Hello, World!"), "hello-world");
        assert!(album_link("us", "  ", "Title").is_none());
        assert!(song_link("us", " ", "Title", Some("1"), "Album", false).is_none());
        assert!(artist_link("us", "", "Name").is_none());
        assert!(playlist_link("zz", "", "Mix").is_none());
    }

    #[test]
    fn storefront_and_ids_stay_on_the_path() {
        assert_eq!(storefront(" GB "), "gb");
        assert_eq!(storefront(""), "us");
        assert_eq!(storefront("usa"), "us");
        assert_eq!(storefront("../"), "us");
        assert_eq!(
            song_link("us", "1&x", "A", Some("9/2"), "B", false).as_deref(),
            Some("https://music.apple.com/us/album/b/9%2F2?i=1%26x")
        );
    }

    #[test]
    fn external_url_validator_allows_only_clean_https_urls() {
        for ok in [
            "https://github.com/vekhyat/lyra/releases/tag/v0.5.0",
            "https://music.apple.com/us/album/1989/1440935467?i=1440935470",
            "https://example.com:443/path",
        ] {
            assert_eq!(validate_external_url(ok), Ok(ok), "{ok}");
        }
        for bad in [
            "",
            "http://github.com/vekhyat/lyra",
            "HTTPS://github.com/vekhyat/lyra",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "ftp://example.com/file",
            "-flag",
            "--option=value",
            " https://github.com/vekhyat/lyra",
            "https://github.com/vekhyat/lyra ",
            "https://github.com/vekhyat/lyra\nfoo",
            "https://github.com/vekhyat/lyra\r\n",
            "https://github.com/vekhyat/lyra\x00",
            "https://github.com/vekhyat/lyra\x1b[31m",
            "https://github.com/vekhyat/lyra with spaces",
            "https://user:pass@github.com/vekhyat/lyra",
            "https://github.com@evil.example/path",
            "https://github.com\\@evil.example/path",
            "https:///no-host",
            "https://",
            "https://.leadingdot.example/",
            "https://-leadingdash.example/",
        ] {
            assert!(
                validate_external_url(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }
}
