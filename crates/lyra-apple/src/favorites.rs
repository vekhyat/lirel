//! Signed-in song ratings and artist favourites.
//!
//! Song favourites use Apple's account rating resource, which supports both catalog and
//! library-song IDs, removal, hydration, and “Suggest Less” (`value: -1`). Artist favourites
//! use the account favourites resource with `ids[artists]`. These routes are the ones the web
//! player uses; they are not all part of Apple's documented MusicKit API.

use std::collections::{HashMap, HashSet};

use lyra_core::{Error, FavoriteState};
use serde_json::{Value, json};
use ureq::http::Method;

use crate::{API_BASE, AppleMusic, encode_segment};

/// Apple accepts rating queries in batches; fifty keeps URLs comfortably bounded.
const RATING_BATCH: usize = 50;

impl AppleMusic {
    /// Adds or removes a favourite/rating for a catalog or library song.
    ///
    /// Favouriting stores a positive rating (`1`). Unfavouriting deletes the rating; a 404 means
    /// there was no rating to remove and is therefore already the requested state.
    pub fn set_song_favorite(&self, id: &str, favorite: bool) -> Result<(), Error> {
        let (kind, encoded) = song_rating_target(id)?;
        self.require_user()?;
        let url = rating_url(kind, &encoded);
        if favorite {
            self.put_rating(&url, 1)?;
        } else {
            match self.send_api(Method::DELETE, &url, None) {
                Ok(_) => {}
                Err(Error::NotFound) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Stores Apple's dislike rating for “Suggest Less like this”.
    pub fn suggest_less(&self, id: &str) -> Result<(), Error> {
        let (kind, encoded) = song_rating_target(id)?;
        self.require_user()?;
        self.put_rating(&rating_url(kind, &encoded), -1)
    }

    /// Compatibility wrapper for older callers: adding a favourite is a positive rating.
    pub fn add_favorite_song(&self, id: &str) -> Result<(), Error> {
        self.set_song_favorite(id, true)
    }

    /// Reads actual song favourite states for catalog and `i.*` library IDs.
    ///
    /// Responses are parsed conservatively: a malformed page or failed batch leaves those IDs
    /// `Unknown`; only a valid ratings page that omits an ID classifies it as `NotFavorite`.
    pub fn song_favorites(&self, ids: &[String]) -> Result<Vec<(String, FavoriteState)>, Error> {
        self.require_user()?;
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        for raw in ids {
            let id = raw.trim();
            if !id.is_empty() && seen.insert(id.to_string()) {
                order.push(id.to_string());
            }
        }
        if order.is_empty() {
            return Ok(Vec::new());
        }

        let mut catalog = Vec::new();
        let mut library = Vec::new();
        for id in &order {
            match song_rating_target(id) {
                Ok(("songs", _)) => catalog.push(id.clone()),
                Ok(("library-songs", _)) => library.push(id.clone()),
                Ok(_) | Err(_) => {}
            }
        }
        let mut states: HashMap<String, FavoriteState> = order
            .iter()
            .map(|id| (id.clone(), FavoriteState::Unknown))
            .collect();
        let mut answered = false;
        let mut first_error: Option<Error> = None;

        for (kind, group) in [("songs", catalog), ("library-songs", library)] {
            for chunk in group.chunks(RATING_BATCH) {
                let joined = chunk.join(",");
                let path = format!("/v1/me/ratings/{kind}");
                match self.get_query_typed::<Value>(&path, &[("ids", joined.as_str())]) {
                    Ok(value) => match parse_ratings_page(&value, chunk) {
                        Ok(entries) => {
                            answered = true;
                            for (id, state) in entries {
                                states.insert(id, state);
                            }
                        }
                        Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(err);
                            }
                        }
                    },
                    Err(err) => {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                }
            }
        }

        if !answered && let Some(err) = first_error {
            return Err(err);
        }
        Ok(order
            .into_iter()
            .map(|id| {
                let state = states.get(&id).copied().unwrap_or(FavoriteState::Unknown);
                (id, state)
            })
            .collect())
    }

    /// Adds or removes a catalog artist from the signed-in account's favourites.
    pub fn set_artist_favorite(&self, id: &str, favorite: bool) -> Result<(), Error> {
        let url = artist_favorite_url(id)?;
        self.require_user()?;
        let method = if favorite {
            Method::POST
        } else {
            Method::DELETE
        };
        match self.send_api(method, &url, None) {
            Ok(_) => Ok(()),
            Err(Error::NotFound) if !favorite => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn put_rating(&self, url: &str, value: i64) -> Result<(), Error> {
        let body = json!({
            "type": "rating",
            "attributes": { "value": value }
        });
        self.send_api(Method::PUT, url, Some(&body))?;
        Ok(())
    }
}

fn song_rating_target(id: &str) -> Result<(&'static str, String), Error> {
    let id = id.trim();
    if id.is_empty()
        || matches!(
            id.split_once('.').map(|(prefix, _)| prefix),
            Some("r" | "l" | "p")
        )
    {
        return Err(Error::NotFound);
    }
    if let Some(rest) = id.strip_prefix("i.") {
        if rest.is_empty() {
            return Err(Error::NotFound);
        }
        Ok(("library-songs", encode_segment(id)))
    } else {
        Ok(("songs", encode_segment(id)))
    }
}

fn rating_url(kind: &str, encoded_id: &str) -> String {
    format!("{API_BASE}/v1/me/ratings/{kind}/{encoded_id}")
}

fn artist_favorite_url(id: &str) -> Result<String, Error> {
    let id = id.trim();
    if id.is_empty() || id.starts_with("r.") || id.starts_with("l.") || id.starts_with("p.") {
        return Err(Error::NotFound);
    }
    Ok(format!(
        "{API_BASE}/v1/me/favorites?ids[artists]={}",
        encode_segment(id)
    ))
}

#[derive(Clone, Copy)]
enum RatingEntry {
    Known(FavoriteState),
    Malformed,
}

fn parse_ratings_page(
    value: &Value,
    requested: &[String],
) -> Result<Vec<(String, FavoriteState)>, Error> {
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return Err(Error::Other("invalid ratings response".into()));
    };
    let wanted: HashSet<&str> = requested.iter().map(String::as_str).collect();
    let mut seen: HashMap<&str, RatingEntry> = HashMap::new();
    for item in data {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !wanted.contains(id) {
            continue;
        }
        let entry = match object
            .get("attributes")
            .and_then(Value::as_object)
            .and_then(|attributes| attributes.get("value"))
            .and_then(Value::as_i64)
        {
            Some(1) => RatingEntry::Known(FavoriteState::Favorite),
            Some(_) => RatingEntry::Known(FavoriteState::NotFavorite),
            None => RatingEntry::Malformed,
        };
        match (seen.get(id).copied(), entry) {
            (None, entry) => {
                seen.insert(id, entry);
            }
            (Some(RatingEntry::Malformed), _) | (_, RatingEntry::Malformed) => {
                seen.insert(id, RatingEntry::Malformed);
            }
            (Some(RatingEntry::Known(previous)), RatingEntry::Known(next)) if previous != next => {
                seen.insert(id, RatingEntry::Malformed);
            }
            _ => {}
        }
    }
    Ok(requested
        .iter()
        .map(|id| {
            let state = match seen.get(id.as_str()) {
                Some(RatingEntry::Known(state)) => *state,
                Some(RatingEntry::Malformed) => FavoriteState::Unknown,
                None => FavoriteState::NotFavorite,
            };
            (id.clone(), state)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use lyra_core::Credentials;
    use serde_json::json;

    use super::*;

    #[derive(Clone, Debug)]
    struct Request {
        method: String,
        target: String,
        body: String,
        authorization: String,
        media_token: String,
    }

    type Handler = Box<dyn Fn(&Request) -> (u16, String) + Send + Sync>;

    struct TestServer {
        base: String,
        port: u16,
        requests: Arc<Mutex<Vec<Request>>>,
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start(handler: impl Fn(&Request) -> (u16, String) + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let handler: Arc<Handler> = Arc::new(Box::new(handler));
            let (requests_bg, stop_bg) = (Arc::clone(&requests), Arc::clone(&stop));
            let join = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let Some(request) = read_request(&mut stream) else {
                        continue;
                    };
                    requests_bg.lock().unwrap().push(request.clone());
                    let (status, body) = handler(&request);
                    let reason = if (200..300).contains(&status) {
                        "OK"
                    } else {
                        "Status"
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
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

        fn requests(&self) -> Vec<Request> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<Request> {
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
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
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = head.lines();
        let mut parts = lines.next()?.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let header = |name: &str| {
            head.lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.trim().to_string())
                .unwrap_or_default()
        };
        let content_len: usize = header("content-length").parse().unwrap_or(0);
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        Some(Request {
            method,
            target,
            body: String::from_utf8_lossy(&body).into_owned(),
            authorization: header("authorization"),
            media_token: header("media-user-token"),
        })
    }

    fn client(base: &str) -> AppleMusic {
        let agent = ureq::Agent::config_builder()
            .timeout_resolve(Some(Duration::from_secs(2)))
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_recv_response(Some(Duration::from_secs(2)))
            .timeout_global(Some(Duration::from_secs(5)))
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

    #[test]
    fn favorite_request_uses_rating_wire_shape_for_catalog_and_library_songs() {
        for (id, kind) in [("907242702", "songs"), (" i.Uploaded ", "library-songs")] {
            let server = TestServer::start(|_| (200, String::new()));
            let apple = client(&server.base);
            apple.set_song_favorite(id, true).unwrap();
            let requests = server.requests();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.method, "PUT");
            assert_eq!(
                request.target,
                format!("/v1/me/ratings/{kind}/{}", encode_segment(id.trim()))
            );
            assert_eq!(
                serde_json::from_str::<Value>(&request.body).unwrap(),
                json!({"type": "rating", "attributes": {"value": 1}})
            );
            assert!(request.authorization.starts_with("Bearer "));
            assert_eq!(request.media_token, "mut-test");
            assert!(!request.target.contains("mut-test"));
        }
    }

    #[test]
    fn unfavorite_deletes_the_rating_and_treats_404_as_already_removed() {
        for (status, should_pass) in [(204, true), (404, true), (403, false)] {
            let server = TestServer::start(move |_| (status, String::new()));
            let apple = client(&server.base);
            let result = apple.set_song_favorite("907242702", false);
            assert_eq!(result.is_ok(), should_pass, "{status}: {result:?}");
            let requests = server.requests();
            assert_eq!(requests.len(), 1, "no blind retry for status {status}");
            assert_eq!(requests[0].method, "DELETE");
            assert_eq!(requests[0].target, "/v1/me/ratings/songs/907242702");
            assert!(requests[0].body.is_empty());
        }
    }

    #[test]
    fn suggest_less_puts_the_dislike_rating() {
        let server = TestServer::start(|_| (202, String::new()));
        let apple = client(&server.base);
        apple.suggest_less("i.uploaded").unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(
            requests[0].target,
            "/v1/me/ratings/library-songs/i.uploaded"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[0].body).unwrap(),
            json!({"type": "rating", "attributes": {"value": -1}})
        );
    }

    #[test]
    fn mutation_failure_is_not_retried_and_keeps_the_error() {
        for (status, expected) in [(500, "HTTP 500"), (429, "HTTP 429")] {
            let server = TestServer::start(move |_| (status, "ignored".into()));
            let apple = client(&server.base);
            let err = apple
                .set_song_favorite("907242702", true)
                .expect_err("server failure");
            assert!(err.to_string().contains(expected), "{err}");
            assert_eq!(
                server.requests().len(),
                1,
                "mutations must not retry HTTP {status}"
            );
        }
    }

    #[test]
    fn blank_and_library_scoped_artist_ids_are_rejected_before_network() {
        let server = TestServer::start(|_| (200, String::new()));
        let apple = client(&server.base);
        for id in ["", "   ", "r.Artist", "l.Album", "p.Playlist"] {
            assert!(matches!(
                apple.set_song_favorite(id, true),
                Err(Error::NotFound)
            ));
        }
        for id in ["", "r.Artist", "l.Album", "p.Playlist"] {
            assert!(matches!(
                apple.set_artist_favorite(id, true),
                Err(Error::NotFound)
            ));
            assert!(matches!(artist_favorite_url(id), Err(Error::NotFound)));
        }
        assert!(server.requests().is_empty());
    }

    #[test]
    fn song_favorites_hydrates_both_kinds_and_classifies_missing_and_malformed_entries() {
        let server = TestServer::start(|request| {
            if request.target.starts_with("/v1/me/ratings/songs?") {
                assert!(request.target.contains("ids=101%2C102%2C103%2C104"));
                (
                    200,
                    json!({"data": [
                        {"id": "101", "attributes": {"value": 1}},
                        {"id": "102", "attributes": {"value": -1}},
                        {"id": "103", "attributes": {"value": "bad"}}
                    ]})
                    .to_string(),
                )
            } else {
                assert!(request.target.starts_with("/v1/me/ratings/library-songs?"));
                assert!(request.target.contains("ids=i.201%2Ci.202"));
                (
                    200,
                    json!({"data": [
                        {"id": "i.201", "attributes": {"value": 1}}
                    ]})
                    .to_string(),
                )
            }
        });
        let apple = client(&server.base);
        let ids = vec![
            "101".into(),
            "102".into(),
            "103".into(),
            "104".into(),
            "i.201".into(),
            "i.202".into(),
        ];
        let states: HashMap<String, FavoriteState> =
            apple.song_favorites(&ids).unwrap().into_iter().collect();
        assert_eq!(states["101"], FavoriteState::Favorite);
        assert_eq!(states["102"], FavoriteState::NotFavorite);
        assert_eq!(states["103"], FavoriteState::Unknown);
        assert_eq!(states["104"], FavoriteState::NotFavorite);
        assert_eq!(states["i.201"], FavoriteState::Favorite);
        assert_eq!(states["i.202"], FavoriteState::NotFavorite);
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn malformed_or_failed_ratings_pages_return_error_or_unknown_not_false() {
        for (status, body, expect_error) in [
            (403, "{}", true),
            (200, "not json", true),
            (200, r#"{"data":{}}"#, true),
            (200, r#"{"data":[{"id":"101"}]}"#, false),
        ] {
            let server = TestServer::start(move |_| (status, body.to_string()));
            let apple = client(&server.base);
            let result = apple.song_favorites(&["101".into()]);
            if expect_error {
                assert!(result.is_err(), "{status} {body}");
            } else {
                assert_eq!(
                    result.unwrap(),
                    [("101".to_string(), FavoriteState::Unknown)]
                );
            }
        }
    }

    #[test]
    fn hydration_does_not_send_library_scoped_non_song_ids() {
        let server = TestServer::start(|_| (200, r#"{"data":[]}"#.into()));
        let apple = client(&server.base);
        let ids = vec!["r.artist".into(), "l.album".into(), "p.playlist".into()];
        let states = apple.song_favorites(&ids).unwrap();
        assert_eq!(states.len(), 3);
        assert!(
            states
                .iter()
                .all(|(_, state)| *state == FavoriteState::Unknown)
        );
        assert!(server.requests().is_empty());
    }

    #[test]
    fn song_favorites_has_no_network_work_when_signed_out_or_empty() {
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            signed_out.song_favorites(&["101".into()]),
            Err(Error::Unauthorized)
        ));
        let server = TestServer::start(|_| (200, r#"{"data":[]}"#.into()));
        let apple = client(&server.base);
        assert!(apple.song_favorites(&[" ".into()]).unwrap().is_empty());
        assert!(server.requests().is_empty());
    }

    #[test]
    fn favorite_artist_exact_wire_request_and_delete_404_handling() {
        let server = TestServer::start(|request| match request.method.as_str() {
            "POST" => (202, String::new()),
            "DELETE" => (404, String::new()),
            _ => (405, String::new()),
        });
        let apple = client(&server.base);
        apple.set_artist_favorite("159 & friends", true).unwrap();
        apple.set_artist_favorite("159", false).unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].target,
            "/v1/me/favorites?ids[artists]=159%20%26%20friends"
        );
        assert!(requests[0].body.is_empty());
        assert_eq!(requests[1].method, "DELETE");
        assert_eq!(requests[1].target, "/v1/me/favorites?ids[artists]=159");
    }

    #[test]
    fn favorite_artist_failure_is_not_retried() {
        let server = TestServer::start(|_| (500, String::new()));
        let apple = client(&server.base);
        assert!(apple.set_artist_favorite("159", true).is_err());
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn favorite_does_not_call_network_when_signed_out_or_blank() {
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            signed_out.set_song_favorite("907242702", true),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            signed_out.suggest_less("907242702"),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            signed_out.set_artist_favorite("159", true),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(song_rating_target("  "), Err(Error::NotFound)));
    }

    #[test]
    fn a_duplicate_rating_with_one_malformed_entry_is_unknown() {
        let page = json!({"data":[
            {"id":"101","attributes":{"value":1}},
            {"id":"101","attributes":{}}
        ]});
        assert_eq!(
            parse_ratings_page(&page, &["101".into()]).unwrap(),
            [("101".to_string(), FavoriteState::Unknown)]
        );
    }
}
