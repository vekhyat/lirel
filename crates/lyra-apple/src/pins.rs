//! The signed-in account's library pins: ordered playlists and songs on Apple's servers.
//!
//! The web player reads `/v1/me/library/pins?meta=libraryPin` and changes pins with
//! `POST`/`DELETE /v1/me/library/pins/{id}`. New pins and moves answer `202 Accepted`
//! and apply asynchronously, so callers refresh the list to reconcile the change.

use std::collections::HashSet;

use lyra_core::{Error, LibraryPin, LibraryPinKind};
use serde_json::{Value, json};
use ureq::http::Method;

use crate::{API_BASE, AppleMusic, encode_segment};

const PINS_PATH: &str = "/v1/me/library/pins";
const PINS_QUERY: &[(&str, &str)] = &[("meta", "libraryPin"), ("limit", "25")];

pub(crate) fn library_pins(client: &AppleMusic) -> lyra_core::Result<Vec<LibraryPin>> {
    client.require_user()?;
    let mut pages = 0usize;
    let first: Value = client.get_query_typed(PINS_PATH, PINS_QUERY)?;
    let (mut next, mut page) = parse_page(&first)?;
    pages += 1;
    let mut pins = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_urls = HashSet::new();
    append_unique(&mut pins, &mut seen_ids, page.drain(..))?;
    while let Some(candidate) = next.take() {
        if pages >= crate::MAX_PAGES {
            return Err(Error::Incomplete);
        }
        let Some(url) = crate::accept_page_url_with(
            &candidate,
            &mut seen_urls,
            |url| client.absolute_url(url),
            |url| client.url_allowed(url),
        )
        .map_err(|_| Error::Incomplete)?
        else {
            return Err(Error::Incomplete);
        };
        let extra = crate::missing_page_query(&url, PINS_QUERY);
        let value: Value = client
            .get_query_typed(&url, &extra)
            .map_err(|_| Error::Incomplete)?;
        let (next_page, mut items) = parse_page(&value)?;
        append_unique(&mut pins, &mut seen_ids, items.drain(..))?;
        next = next_page;
        pages += 1;
    }
    Ok(pins)
}

fn append_unique(
    pins: &mut Vec<LibraryPin>,
    seen: &mut HashSet<String>,
    items: impl IntoIterator<Item = LibraryPin>,
) -> lyra_core::Result<()> {
    for pin in items {
        if pin.id.trim().is_empty() {
            return Err(Error::Incomplete);
        }
        if seen.insert(pin.id.clone()) {
            pins.push(pin);
        }
    }
    Ok(())
}

fn parse_page(value: &Value) -> lyra_core::Result<(Option<String>, Vec<LibraryPin>)> {
    let object = value.as_object().ok_or(Error::Incomplete)?;
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or(Error::Incomplete)?;
    let mut pins = Vec::with_capacity(data.len());
    for item in data {
        let item = item.as_object().ok_or(Error::Incomplete)?;
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or(Error::Incomplete)?;
        let kind = match item.get("type").and_then(Value::as_str).map(str::trim) {
            Some("library-playlists" | "library-playlist") => LibraryPinKind::Playlist,
            Some(
                "library-songs" | "library-song" | "library-music-videos" | "library-music-video",
            ) => LibraryPinKind::Song,
            Some(_) | None => match LibraryPinKind::from_id(id) {
                Some(kind) => kind,
                None => continue,
            },
        };
        let position_uuid = item
            .get("meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("libraryPin"))
            .and_then(Value::as_object)
            .and_then(|pin| pin.get("positionUUID"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|position| !position.is_empty())
            .map(str::to_string);
        pins.push(LibraryPin::new(id, kind, position_uuid));
    }
    let next = object
        .get("next")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|next| !next.is_empty())
        .map(str::to_string);
    Ok((next, pins))
}

pub(crate) fn set_playlist_pinned(
    client: &AppleMusic,
    id: &str,
    pinned: bool,
) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    if id.is_empty() || id.starts_with("i.") {
        return Err(Error::NotFound);
    }
    set_pin(client, id, pinned)
}

pub(crate) fn move_playlist_pin(
    client: &AppleMusic,
    id: &str,
    after: &str,
) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    let after = after.trim();
    if id.is_empty() || id.starts_with("i.") || after.is_empty() {
        return Err(Error::NotFound);
    }
    let url = format!(
        "{API_BASE}/v1/me/library/pins/{}?after={}",
        encode_segment(id),
        encode_segment(after)
    );
    client.send_api(Method::POST, &url, Some(&json!({})))?;
    Ok(())
}

pub(crate) fn set_song_pinned(
    client: &AppleMusic,
    id: &str,
    pinned: bool,
) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    let Some(rest) = id.strip_prefix("i.") else {
        return Err(Error::NotFound);
    };
    if rest.is_empty() {
        return Err(Error::NotFound);
    }
    set_pin(client, id, pinned)
}

fn set_pin(client: &AppleMusic, id: &str, pinned: bool) -> lyra_core::Result<()> {
    let url = format!("{API_BASE}/v1/me/library/pins/{}", encode_segment(id));
    if pinned {
        client.send_api(Method::POST, &url, Some(&json!({})))?;
    } else {
        match client.send_api(Method::DELETE, &url, None) {
            Ok(_) | Err(Error::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}
