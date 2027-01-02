//! Library playlist writes (`POST /v1/me/library/playlists`, append, rewrite, and delete).

use std::collections::HashSet;

use lyra_core::{CreatePlaylistOutcome, Playlist, PlaylistTrackKind, PlaylistTrackRef, Track};
use serde_json::{Value, json};
use ureq::http::Method;

use crate::wire::{ApiPage, RawResource};
use crate::{API_BASE, AppleMusic, SendFailure, encode_segment, map};

/// Apple Music accepts at most 100 playlist track items per write request.
const MAX_PLAYLIST_TRACKS_PER_REQUEST: usize = 100;

/// `POST /v1/me/library/playlists`. Prefers the original atomic `relationships.tracks`
/// create body when it works. If the server definitively rejects that body (HTTP 400), it
/// falls back to the flat `attributes` create followed by linking and appending tracks.
///
/// Create requests are never replayed after an uncertain response, and never repeated after a
/// successful create. Partial track attachment is returned as a typed outcome so callers can
/// preserve the server playlist and reconcile instead of inviting a duplicate create.
pub(crate) fn create_library_playlist(
    client: &AppleMusic,
    name: &str,
    description: Option<&str>,
    tracks: &[Track],
) -> lyra_core::Result<Playlist> {
    match create_library_playlist_outcome(client, name, description, tracks)? {
        CreatePlaylistOutcome::Complete(playlist) => Ok(playlist),
        CreatePlaylistOutcome::TracksIncomplete { error, .. } => Err(error),
        CreatePlaylistOutcome::ResponseUnreadable(error) => Err(error),
    }
}

pub(crate) fn create_library_playlist_outcome(
    client: &AppleMusic,
    name: &str,
    description: Option<&str>,
    tracks: &[Track],
) -> lyra_core::Result<CreatePlaylistOutcome> {
    client.require_user()?;
    // Apple rejects playlist track writes with more than 100 items, so only the first batch
    // rides on the create request and the rest are appended in ordered chunks.
    let batches = track_batches(tracks);
    if let Some((first, rest)) = batches.split_first() {
        let (url, body) = create_request(name, description, Some(*first))?;
        match client.post_api_checked(&url, Some(&body)) {
            Ok(posted) => {
                let mut playlist = match parse_created_playlist(&posted) {
                    Ok(playlist) => playlist,
                    Err(err) => return Ok(CreatePlaylistOutcome::ResponseUnreadable(err)),
                };
                link_created_playlist(client, &mut playlist);
                // The playlist exists now. Never retry the create if appending fails; preserve
                // the known playlist and let callers reconcile its uncertain tracks.
                if let Err(error) = append_track_batches(client, &playlist.id, rest) {
                    return Ok(CreatePlaylistOutcome::TracksIncomplete { playlist, error });
                }
                fill_sent_tracks(&mut playlist, tracks);
                return Ok(CreatePlaylistOutcome::Complete(playlist));
            }
            Err(SendFailure::Ambiguous(err)) => {
                return Ok(CreatePlaylistOutcome::ResponseUnreadable(err));
            }
            // A 400 is a definitive rejection before creation, so the flat fallback cannot
            // duplicate a playlist. Any uncertain error is returned without another create.
            Err(SendFailure::Definitive(lyra_core::Error::Network(detail)))
                if detail == "HTTP 400" => {}
            Err(SendFailure::Definitive(err)) => return Err(err),
        }
    }

    let (url, body) = create_request(name, description, None)?;
    let posted = match client.post_api_checked(&url, Some(&body)) {
        Ok(posted) => posted,
        Err(SendFailure::Ambiguous(err)) => {
            return Ok(CreatePlaylistOutcome::ResponseUnreadable(err));
        }
        Err(SendFailure::Definitive(err)) => return Err(err),
    };
    let mut playlist = match parse_created_playlist(&posted) {
        Ok(playlist) => playlist,
        Err(err) => return Ok(CreatePlaylistOutcome::ResponseUnreadable(err)),
    };
    link_created_playlist(client, &mut playlist);
    if !batches.is_empty() {
        // The playlist exists now. Never retry the create if appending fails; preserve the
        // known playlist and let callers reconcile its uncertain tracks.
        if let Err(error) = append_track_batches(client, &playlist.id, &batches) {
            return Ok(CreatePlaylistOutcome::TracksIncomplete { playlist, error });
        }
        fill_sent_tracks(&mut playlist, tracks);
    }
    Ok(CreatePlaylistOutcome::Complete(playlist))
}

/// Non-empty track batches of at most 100 items, preserving the requested order.
fn track_batches(tracks: &[Track]) -> Vec<&[Track]> {
    tracks
        .chunks(MAX_PLAYLIST_TRACKS_PER_REQUEST)
        .filter(|batch| batch.iter().any(|track| !track.id.trim().is_empty()))
        .collect()
}

fn append_track_batches(
    client: &AppleMusic,
    id: &str,
    batches: &[&[Track]],
) -> lyra_core::Result<()> {
    for batch in batches {
        add_playlist_tracks(client, id, batch)?;
    }
    Ok(())
}

fn parse_created_playlist(posted: &[u8]) -> lyra_core::Result<Playlist> {
    let page: ApiPage<RawResource> = serde_json::from_slice(posted)
        .map_err(|_| lyra_core::Error::Other("invalid JSON response".into()))?;
    playlist_from_create_response(page)
}

fn link_created_playlist(client: &AppleMusic, playlist: &mut Playlist) {
    // A failed catalog link must not turn this into a failed create that callers retry;
    // pinning retries the link when the playlist is explicitly pinned.
    match link_library_playlist_catalog(client, &playlist.id) {
        Ok(()) => playlist.has_catalog = Some(true),
        Err(err) => {
            playlist.has_catalog = Some(false);
            log::debug!("playlist catalog link unavailable: {err}");
        }
    }
}

fn fill_sent_tracks(playlist: &mut Playlist, tracks: &[Track]) {
    if playlist.tracks.is_empty() {
        playlist.tracks = tracks
            .iter()
            .filter(|track| !track.id.trim().is_empty())
            .cloned()
            .collect();
    }
}

/// `POST /v1/me/library/playlists/{id}/catalog`. Required so official Apple clients show a
/// newly created playlist's pin on other devices.
pub(crate) fn link_library_playlist_catalog(
    client: &AppleMusic,
    id: &str,
) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    let url = format!(
        "{API_BASE}/v1/me/library/playlists/{}/catalog",
        encode_segment(id)
    );
    client.post_api(&url, Some(&json!({})))?;
    Ok(())
}

/// Read paths tolerate missing data, but a write needs an explicit array on every page.
/// In particular, a relationship with only an href does not confirm an empty playlist.
#[derive(serde::Deserialize)]
struct UpdatePage<T> {
    data: Vec<T>,
    next: Option<String>,
}

/// Fresh, complete paged playlist snapshot for a full-list rewrite.
///
/// An omitted `relationships.tracks` leaves the list unknown rather than confirmed empty.
/// Any unmapped/unsupported track, pagination loop, or failed page rejects the whole snapshot
/// so callers cannot replace a partial list.
pub(crate) fn library_playlist_for_update(
    client: &AppleMusic,
    id: &str,
) -> lyra_core::Result<(Playlist, Vec<PlaylistTrackRef>)> {
    client.require_user()?;
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    let encoded = encode_segment(id);
    let page: UpdatePage<Value> = client.get_query_typed(
        &format!("/v1/me/library/playlists/{encoded}"),
        &[
            ("include", "tracks,catalog"),
            ("extend[library-playlists]", "tags"),
        ],
    )?;
    let mut resources = page.data.into_iter();
    let mut resource = resources.next().ok_or(lyra_core::Error::NotFound)?;
    if resources.next().is_some() {
        return Err(lyra_core::Error::Incomplete);
    }
    let relationship = resource
        .pointer_mut("/relationships/tracks")
        .ok_or(lyra_core::Error::Incomplete)?
        .take();
    let tracks_rel: UpdatePage<RawResource> =
        serde_json::from_value(relationship).map_err(|_| lyra_core::Error::Incomplete)?;
    let resource = serde_json::from_value(resource).map_err(|_| lyra_core::Error::Incomplete)?;
    let mut raw_next = tracks_rel.next.filter(|next| !next.trim().is_empty());
    let mut tracks = Vec::new();
    let mut refs = Vec::new();
    append_checked_tracks(tracks_rel.data, &mut tracks, &mut refs)?;

    let mut seen = HashSet::new();
    let mut pages = 1usize;
    while let Some(candidate) = raw_next.take() {
        if pages >= crate::MAX_PAGES {
            return Err(lyra_core::Error::Incomplete);
        }
        let Some(url) = crate::accept_page_url_with(
            &candidate,
            &mut seen,
            |url| client.absolute_url(url),
            |url| client.url_allowed(url),
        )
        .map_err(|_| lyra_core::Error::Incomplete)?
        else {
            return Err(lyra_core::Error::Incomplete);
        };
        let page: UpdatePage<RawResource> = client
            .get_query_typed(&url, &[])
            .map_err(|_| lyra_core::Error::Incomplete)?;
        append_checked_tracks(page.data, &mut tracks, &mut refs)?;
        raw_next = page.next.filter(|next| !next.trim().is_empty());
        pages += 1;
    }

    let mut playlist =
        map::into_playlist(resource, Vec::new()).ok_or(lyra_core::Error::NotFound)?;
    if playlist.id.trim() != id {
        return Err(lyra_core::Error::Incomplete);
    }
    playlist.is_library = true;
    playlist.tracks = tracks;
    for track in &mut playlist.tracks {
        track.source = Some(lyra_core::PlaySource::Playlist(id.to_string()));
    }
    Ok((playlist, refs))
}

fn append_checked_tracks(
    raw: Vec<RawResource>,
    tracks: &mut Vec<Track>,
    refs: &mut Vec<PlaylistTrackRef>,
) -> lyra_core::Result<()> {
    for resource in raw {
        let reference = raw_track_ref(&resource).ok_or(lyra_core::Error::Incomplete)?;
        let track = map::into_track(resource).ok_or(lyra_core::Error::Incomplete)?;
        refs.push(reference);
        tracks.push(track);
    }
    Ok(())
}

fn raw_track_ref(resource: &RawResource) -> Option<PlaylistTrackRef> {
    let id = resource.id.as_deref()?.trim();
    if id.is_empty() {
        return None;
    }
    let kind = PlaylistTrackKind::from_api(resource.kind.trim())?;
    (kind.is_library() == id.starts_with("i.")).then(|| PlaylistTrackRef {
        id: id.to_string(),
        kind,
    })
}

/// Reorders or removes existing occurrences after a fresh complete snapshot comparison.
///
/// The URL and replacement body are built before `guard`; the guarded PUT transport calls
/// `guard` once more immediately before sending. Apple's API documents no conditional write for
/// this route, so this narrows the race window but cannot make the replacement atomic.
pub(crate) fn edit_library_playlist_tracks_guarded(
    client: &AppleMusic,
    id: &str,
    expected: &[PlaylistTrackRef],
    desired: &[PlaylistTrackRef],
    guard: &dyn Fn() -> lyra_core::Result<()>,
) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    // Prepare everything independent of the fresh snapshot before the GET, so only checking
    // the snapshot and the guarded PUT remain between the final read and the write.
    let preserves = lyra_core::playlist_rewrite_preserves_contents(expected, desired);
    let request = replace_request(id, desired);
    let (playlist, current) = library_playlist_for_update(client, id)?;
    if !playlist.is_library || !playlist.can_edit || playlist.is_favorite_songs() {
        return Err(lyra_core::Error::ReadOnly);
    }
    if current != expected || !preserves {
        return Err(lyra_core::Error::Conflict);
    }
    let (url, body) = request?;
    client.put_api_guarded(&url, &body, guard)?;
    Ok(())
}

/// Replaces the complete track list with the exact supplied occurrence identities.
pub(crate) fn replace_library_playlist_tracks(
    client: &AppleMusic,
    id: &str,
    tracks: &[PlaylistTrackRef],
) -> lyra_core::Result<()> {
    client.require_user()?;
    let (url, body) = replace_request(id, tracks)?;
    client.put_api_guarded(&url, &body, &|| Ok::<(), lyra_core::Error>(()))?;
    Ok(())
}

fn replace_request(id: &str, tracks: &[PlaylistTrackRef]) -> lyra_core::Result<(String, Value)> {
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    if tracks.iter().any(|track| {
        track.id.trim().is_empty() || track.kind.is_library() != track.id.starts_with("i.")
    }) {
        return Err(lyra_core::Error::NotFound);
    }
    let data: Vec<Value> = tracks
        .iter()
        .map(|track| json!({ "id": track.id, "type": track.kind.as_str() }))
        .collect();
    let url = format!(
        "{API_BASE}/v1/me/library/playlists/{}/tracks",
        encode_segment(id)
    );
    Ok((url, json!({ "data": data })))
}

/// Deletes an editable library playlist from the signed-in account.
pub(crate) fn delete_library_playlist(client: &AppleMusic, id: &str) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    let url = format!("{API_BASE}/v1/me/library/playlists/{}", encode_segment(id));
    client.send_api(Method::DELETE, &url, None)?;
    Ok(())
}

/// `POST /v1/me/library/playlists/{id}/tracks`. An empty track list does not call.
/// More than 100 tracks are sent as ordered requests of at most 100 items.
pub(crate) fn add_playlist_tracks(
    client: &AppleMusic,
    id: &str,
    tracks: &[Track],
) -> lyra_core::Result<()> {
    client.require_user()?;
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    for batch in tracks.chunks(MAX_PLAYLIST_TRACKS_PER_REQUEST) {
        let Some((url, body)) = add_request(id, batch)? else {
            continue;
        };
        client.post_api(&url, Some(&body))?;
    }
    Ok(())
}

fn create_request(
    name: &str,
    description: Option<&str>,
    tracks: Option<&[Track]>,
) -> lyra_core::Result<(String, Value)> {
    let name = name.trim();
    if name.is_empty() {
        return Err(lyra_core::Error::Other("playlist name is empty".into()));
    }
    let mut attributes = json!({ "name": name });
    if let Some(desc) = description.map(str::trim).filter(|t| !t.is_empty()) {
        attributes["description"] = json!(desc);
    }
    let mut body = json!({ "attributes": attributes });
    if let Some(tracks) = tracks {
        let refs = track_refs(tracks);
        if !refs.is_empty() {
            body["relationships"] = json!({ "tracks": { "data": refs } });
        }
    }
    Ok((format!("{API_BASE}/v1/me/library/playlists"), body))
}

/// `None` when every track id is blank: nothing to append, and no request to send.
fn add_request(id: &str, tracks: &[Track]) -> lyra_core::Result<Option<(String, Value)>> {
    let id = id.trim();
    if id.is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    let refs = track_refs(tracks);
    if refs.is_empty() {
        return Ok(None);
    }
    let url = format!(
        "{API_BASE}/v1/me/library/playlists/{}/tracks",
        encode_segment(id)
    );
    Ok(Some((url, json!({ "data": refs }))))
}

fn track_refs(tracks: &[Track]) -> Vec<Value> {
    tracks
        .iter()
        .filter_map(|track| {
            let id = track.id.trim();
            if id.is_empty() {
                return None;
            }
            let kind = match (id.starts_with("i."), track.is_music_video) {
                (true, true) => "library-music-videos",
                (true, false) => "library-songs",
                (false, true) => "music-videos",
                (false, false) => "songs",
            };
            Some(json!({ "id": id, "type": kind }))
        })
        .collect()
}

fn playlist_from_create_response(page: ApiPage<RawResource>) -> lyra_core::Result<Playlist> {
    let resource = page
        .data
        .into_iter()
        .next()
        .ok_or(lyra_core::Error::NotFound)?;
    let mut playlist =
        map::into_playlist(resource, Vec::new()).ok_or(lyra_core::Error::NotFound)?;
    if playlist.id.trim().is_empty() {
        return Err(lyra_core::Error::NotFound);
    }
    playlist.is_library = true;
    Ok(playlist)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_core::{Catalog, Credentials};

    fn track(id: &str, video: bool) -> Track {
        Track {
            id: id.into(),
            title: "Halo".into(),
            is_music_video: video,
            ..Track::default()
        }
    }

    fn fixture_text(url: &str, body: &Value) -> String {
        format!(
            "POST {url}\n{}",
            serde_json::to_string(body).unwrap_or_default()
        )
    }

    #[test]
    fn create_request_matches_the_fixture_and_carries_no_token() {
        let tracks = [
            track("907242702", false),
            track("i.4Xk", false),
            track("  ", false),
            track("159468287", true),
        ];
        let (url, body) =
            create_request("Harbour Lights", Some("Night drives"), Some(&tracks)).unwrap();
        let text = fixture_text(&url, &body);
        assert_eq!(
            text,
            include_str!("../tests/fixtures/create_playlist_request.txt").trim_end()
        );
        assert!(
            !text.contains("Bearer")
                && !text.contains("Media-User-Token")
                && !text.to_lowercase().contains("token")
        );
        assert_eq!(
            body,
            json!({
                "attributes": {
                    "name": "Harbour Lights",
                    "description": "Night drives"
                },
                "relationships": {
                    "tracks": {
                        "data": [
                            {"id": "907242702", "type": "songs"},
                            {"id": "i.4Xk", "type": "library-songs"},
                            {"id": "159468287", "type": "music-videos"}
                        ]
                    }
                }
            })
        );
        assert!(body.get("data").is_none());
        let (_, flat) = create_request("Harbour Lights", Some("Night drives"), None).unwrap();
        assert_eq!(
            flat,
            json!({
                "attributes": {
                    "name": "Harbour Lights",
                    "description": "Night drives"
                }
            })
        );
        assert!(flat.get("relationships").is_none());
        let (_, bare) = create_request("  Only Name  ", Some("   "), None).unwrap();
        assert_eq!(bare, json!({ "attributes": { "name": "Only Name" } }));
        assert!(create_request("   ", None, None).is_err());
    }

    #[test]
    fn add_request_matches_the_fixture_and_encodes_the_id() {
        let (url, body) = add_request(
            "p.RB1AAkGsv74Zkl",
            &[track("907242702", false), track("i.4Xk", false)],
        )
        .unwrap()
        .unwrap();
        let text = fixture_text(&url, &body);
        assert_eq!(
            text,
            include_str!("../tests/fixtures/add_playlist_tracks_request.txt").trim_end()
        );
        assert!(!text.contains("Bearer"));
        let (encoded, _) = add_request("p.a/b", &[track("1", false)]).unwrap().unwrap();
        assert!(encoded.ends_with("/playlists/p.a%2Fb/tracks"));
        assert_eq!(encoded.matches("playlists/").count(), 1);
        assert!(add_request("  ", &[track("1", false)]).is_err());
        assert!(add_request("p.1", &[track("  ", false)]).unwrap().is_none());
    }

    #[test]
    fn create_response_keeps_the_sent_tracks_and_can_edit() {
        let page: ApiPage<RawResource> = serde_json::from_str(include_str!(
            "../tests/fixtures/create_playlist_response.json"
        ))
        .unwrap();
        let mut playlist = playlist_from_create_response(page).unwrap();
        assert!(playlist.tracks.is_empty());
        fill_sent_tracks(&mut playlist, &[track("907242702", false)]);
        assert_eq!(playlist.id, "p.RB1AAkGsv74Zkl");
        assert_eq!(playlist.title, "Harbour Lights");
        assert_eq!(playlist.description.as_deref(), Some("Night drives"));
        assert!(playlist.is_library);
        assert!(playlist.can_edit);
        assert_eq!(playlist.has_catalog, Some(false));
        assert_eq!(playlist.date_added.as_deref(), Some("2021-09-30T13:28:29Z"));
        assert_eq!(playlist.tracks.len(), 1);
        assert_eq!(playlist.tracks[0].id, "907242702");
        assert!(matches!(
            playlist_from_create_response(ApiPage::default()),
            Err(lyra_core::Error::NotFound)
        ));
    }

    #[test]
    fn writes_do_not_call_the_network_when_signed_out_or_unnamed() {
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            create_library_playlist(&signed_out, "Harbour", None, &[]),
            Err(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            add_playlist_tracks(&signed_out, "p.1", &[track("1", false)]),
            Err(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            link_library_playlist_catalog(&signed_out, "p.1"),
            Err(lyra_core::Error::Unauthorized)
        ));

        let signed_in = AppleMusic::new(Credentials {
            developer_token: "dev-token".into(),
            media_user_token: "user-token".into(),
            storefront: "us".into(),
        });
        let missing = create_library_playlist(&signed_in, "  ", None, &[]).unwrap_err();
        assert!(missing.to_string().contains("name"));
        assert!(!missing.to_string().contains("user-token"));
        assert!(matches!(
            link_library_playlist_catalog(&signed_in, "  "),
            Err(lyra_core::Error::NotFound)
        ));
        add_playlist_tracks(&signed_in, "p.1", &[]).unwrap();
    }

    #[test]
    fn playlist_post_refuses_an_off_host_url() {
        let client = AppleMusic::new(Credentials {
            developer_token: "dev-token".into(),
            media_user_token: "user-token".into(),
            storefront: "us".into(),
        });
        let err = client
            .post_api(
                "https://evil.example/v1/me/library/playlists?token=secret",
                Some(&json!({})),
            )
            .unwrap_err();
        assert!(err.to_string().contains("refused"));
        assert!(!err.to_string().contains("secret"));
        assert!(!err.to_string().contains("user-token"));
    }

    struct FakeAmp {
        base: String,
        port: u16,
        requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeAmp {
        fn start(
            handler: impl Fn(&str, &str, usize) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            use std::io::Write;
            use std::net::TcpListener;
            use std::sync::Arc;
            use std::sync::Mutex;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            use std::thread;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let counter = Arc::new(AtomicUsize::new(0));
            let handler = Arc::new(handler);
            let (requests_bg, stop_bg) = (Arc::clone(&requests), Arc::clone(&stop));
            let join = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let (handler, requests, counter) = (
                        Arc::clone(&handler),
                        Arc::clone(&requests_bg),
                        Arc::clone(&counter),
                    );
                    thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let Some((method, target, body)) = read_request(&stream) else {
                            return;
                        };
                        let seq = counter.fetch_add(1, Ordering::SeqCst);
                        requests
                            .lock()
                            .unwrap()
                            .push((method.clone(), target.clone(), body));
                        let (status, body) = handler(&method, &target, seq);
                        let response = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                port,
                requests,
                stop,
                join: Some(join),
            }
        }

        fn requests(&self) -> Vec<(String, String, String)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for FakeAmp {
        fn drop(&mut self) {
            use std::net::TcpStream;
            use std::sync::atomic::Ordering;

            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn read_request(mut stream: &std::net::TcpStream) -> Option<(String, String, String)> {
        use std::io::Read;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = head.lines();
        let mut parts = lines.next()?.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let content_len: usize = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body_end = (header_end + content_len).min(buf.len());
        let body = String::from_utf8_lossy(&buf[header_end..body_end]).into_owned();
        Some((method, target, body))
    }

    fn test_client(base: &str) -> AppleMusic {
        let agent = ureq::Agent::config_builder()
            .timeout_resolve(Some(std::time::Duration::from_secs(2)))
            .timeout_connect(Some(std::time::Duration::from_secs(2)))
            .timeout_recv_response(Some(std::time::Duration::from_secs(2)))
            .timeout_global(Some(std::time::Duration::from_secs(5)))
            .https_only(false)
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        AppleMusic::with_test_base(
            Credentials {
                developer_token: "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxOTk5OTk5OTk5fQ.sig".into(),
                media_user_token: "mut-test".into(),
                storefront: "us".into(),
            },
            base.to_string(),
            agent,
        )
    }

    fn tracks_range(range: std::ops::Range<usize>) -> Vec<Track> {
        range
            .map(|i| Track {
                id: format!("song-{i}"),
                title: format!("Song {i}"),
                ..Track::default()
            })
            .collect()
    }

    fn track_ids_from_body(body: &str, atomic: bool) -> Vec<String> {
        let body: Value = serde_json::from_str(body).unwrap();
        let items = if atomic {
            body.pointer("/relationships/tracks/data")
        } else {
            body.get("data")
        }
        .and_then(Value::as_array)
        .expect("track list");
        items
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn create_playlist_batches_more_than_100_tracks_into_ordered_posts() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Long Mix","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let server = FakeAmp::start(move |method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                (201, created.clone())
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                (200, r#"{"data":[]}"#.into())
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                (204, String::new())
            } else {
                (404, "{}".into())
            }
        });
        let client = test_client(&server.base);
        let tracks = tracks_range(0..250);
        let outcome = client
            .create_library_playlist_outcome("Long Mix", None, &tracks)
            .unwrap();
        let CreatePlaylistOutcome::Complete(playlist) = outcome else {
            panic!("expected complete create");
        };
        assert_eq!(playlist.id, "p.new");
        assert_eq!(playlist.tracks.len(), 250);

        let requests = server.requests();
        let paths: Vec<&str> = requests.iter().map(|(_, path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/v1/me/library/playlists",
                "/v1/me/library/playlists/p.new/catalog",
                "/v1/me/library/playlists/p.new/tracks",
                "/v1/me/library/playlists/p.new/tracks",
            ]
        );
        let created_ids = track_ids_from_body(&requests[0].2, true);
        let first_append = track_ids_from_body(&requests[2].2, false);
        let second_append = track_ids_from_body(&requests[3].2, false);
        assert_eq!(
            [created_ids.len(), first_append.len(), second_append.len()],
            [100, 100, 50]
        );
        let all_ids: Vec<String> = created_ids
            .into_iter()
            .chain(first_append)
            .chain(second_append)
            .collect();
        let expected: Vec<String> = (0..250).map(|i| format!("song-{i}")).collect();
        assert_eq!(all_ids, expected);
    }

    #[test]
    fn create_playlist_append_failure_reports_nothing_retried() {
        let created = r#"{"data":[{"id":"p.new","type":"library-playlists","attributes":{"name":"Long Mix","canEdit":true,"hasCatalog":false}}]}"#.to_string();
        let server = FakeAmp::start(move |method, path, seq| {
            if method == "POST" && path == "/v1/me/library/playlists" {
                (201, created.clone())
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/catalog" {
                (200, r#"{"data":[]}"#.into())
            } else if method == "POST"
                && path == "/v1/me/library/playlists/p.new/tracks"
                && seq == 2
            {
                (204, String::new())
            } else if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                (500, "{}".into())
            } else {
                (404, "{}".into())
            }
        });
        let client = test_client(&server.base);
        let tracks = tracks_range(0..250);
        let outcome = client
            .create_library_playlist_outcome("Long Mix", None, &tracks)
            .unwrap();
        let CreatePlaylistOutcome::TracksIncomplete { playlist, error } = outcome else {
            panic!("expected incomplete create");
        };
        assert_eq!(playlist.id, "p.new");
        assert!(matches!(error, lyra_core::Error::Network(_)));
        let requests = server.requests();
        let paths: Vec<&str> = requests.iter().map(|(_, path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/v1/me/library/playlists",
                "/v1/me/library/playlists/p.new/catalog",
                "/v1/me/library/playlists/p.new/tracks",
                "/v1/me/library/playlists/p.new/tracks",
            ],
            "a failed append chunk must not repeat the playlist create"
        );
        assert_eq!(track_ids_from_body(&requests[2].2, false).len(), 100);
        assert_eq!(track_ids_from_body(&requests[3].2, false).len(), 50);
    }

    #[test]
    fn add_playlist_tracks_batches_more_than_100_tracks_into_ordered_posts() {
        let server = FakeAmp::start(|method, path, _| {
            if method == "POST" && path == "/v1/me/library/playlists/p.new/tracks" {
                (204, String::new())
            } else {
                (404, "{}".into())
            }
        });
        let client = test_client(&server.base);
        let tracks = tracks_range(0..250);
        client.add_playlist_tracks("p.new", &tracks).unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|(method, path, _)| {
            method == "POST" && path == "/v1/me/library/playlists/p.new/tracks"
        }));
        let batches: Vec<Vec<String>> = requests
            .iter()
            .map(|(_, _, body)| track_ids_from_body(body, false))
            .collect();
        assert_eq!(
            batches.iter().map(Vec::len).collect::<Vec<_>>(),
            [100, 100, 50]
        );
        let all_ids: Vec<String> = batches.into_iter().flatten().collect();
        let expected: Vec<String> = (0..250).map(|i| format!("song-{i}")).collect();
        assert_eq!(all_ids, expected);
    }
}
