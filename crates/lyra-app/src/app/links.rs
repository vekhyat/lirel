//! Routing Apple Music links received from outside the app.

use rune::Tx;

use super::{Lyra, Page};
use crate::links::{AppleMusicLink, LinkError, parse_deep_link};

pub(crate) const MAX_PENDING_APPLE_LINKS: usize = 16;

/// Rune's `App::on_open_url` hook. It runs on the UI thread for cold-launch links and
/// links forwarded from later launches through Rune's single-instance IPC.
pub(crate) fn on_open_url(s: &mut Lyra, url: &str, tx: &mut Tx) {
    s.receive_external_url(url, tx);
}

impl Lyra {
    /// Parses and accepts one external link. Raw link text is never logged or kept.
    pub(crate) fn receive_external_url(&mut self, raw: &str, tx: &mut Tx) {
        match parse_deep_link(raw) {
            Ok(link) => {
                if self.links_ready {
                    self.bring_window_forward(tx);
                }
                self.accept_apple_link(link, tx);
            }
            Err(LinkError::Unsupported) => {
                if self.links_ready {
                    self.bring_window_forward(tx);
                }
                self.show_error_toast(tr!("toast.link_unsupported"));
            }
            Err(LinkError::Invalid) => {
                self.show_error_toast(tr!("toast.link_invalid"));
            }
        }
    }

    fn accept_apple_link(&mut self, link: AppleMusicLink, tx: &mut Tx) {
        if self.links_ready {
            self.prepare_link_window(tx);
            self.route_apple_link(link);
        } else {
            if self.pending_apple_links.len() >= MAX_PENDING_APPLE_LINKS {
                self.pending_apple_links.pop_front();
            }
            self.pending_apple_links.push_back(link);
        }
    }

    /// Called once account restore and catalog setup have finished. Links that arrived
    /// during startup are applied now, in arrival order, with only the newest queued
    /// destinations retained within the bounded queue.
    pub(crate) fn finish_apple_link_startup(&mut self) {
        self.links_ready = true;
        let pending = std::mem::take(&mut self.pending_apple_links);
        if pending.is_empty() {
            return;
        }
        if self.mini.active {
            self.pending_link_exit_mini = true;
        }
        if crate::ui::first_run::shows(self) {
            self.dismiss_setup();
        }
        for link in pending {
            self.route_apple_link(link);
        }
    }

    fn prepare_link_window(&mut self, tx: &mut Tx) {
        if self.mini.active {
            self.set_miniplayer(false, tx);
        }
        if crate::ui::first_run::shows(self) {
            self.dismiss_setup();
        }
    }

    /// Shows, restores and activates the existing window for a link. `AppHandle::open`
    /// handles hidden/minimized windows; the headless/no-handle fallback requests the
    /// primary window key through Rune.
    pub(crate) fn bring_window_forward(&mut self, tx: &mut Tx) {
        if let Some(handle) = &self.handle {
            handle.open();
        } else {
            tx.focus_window("main");
        }
        #[cfg(test)]
        {
            self.link_window_restores = self.link_window_restores.wrapping_add(1);
        }
    }

    fn route_apple_link(&mut self, link: AppleMusicLink) {
        self.link_seq = self.link_seq.wrapping_add(1);
        match link {
            AppleMusicLink::Album { id, song } => self.open_linked_album(id, song),
            AppleMusicLink::Playlist(id) => {
                self.linked_album_song = None;
                self.go(Page::Playlist(id));
            }
            AppleMusicLink::Artist(id) => {
                self.linked_album_song = None;
                self.go(Page::Artist(id));
            }
            AppleMusicLink::Song(id) => self.open_apple_song(id),
        }
    }

    /// Opens an album and marks the song named by a link's `?i=` query (or resolved from
    /// a song link). Ordinary navigation clears the marker.
    pub(crate) fn open_linked_album(&mut self, album_id: String, song: Option<String>) {
        self.linked_album_song = None;
        self.go(Page::Album(album_id));
        self.linked_album_song = song;
    }

    fn open_apple_song(&mut self, id: String) {
        self.linked_album_song = None;
        if let Some(album) = self
            .track_ids
            .get(&id)
            .and_then(|(_, album)| album.clone())
            .filter(|album| !album.trim().is_empty())
        {
            self.open_linked_album(album, Some(id));
            return;
        }
        if self.offline_mode {
            self.show_error_toast(tr!("toast.link_offline"));
            return;
        }
        let seq = self.link_seq;
        let epoch = self.catalog_gen;
        let wanted = id;
        self.spawn(
            "apple music link",
            move |be| be.catalog.song(&wanted),
            move |s, result| {
                if seq != s.link_seq || epoch != s.catalog_gen {
                    return false;
                }
                match result {
                    Ok(track) => match track.album_id.filter(|album| !album.trim().is_empty()) {
                        Some(album) => {
                            s.open_linked_album(album, Some(track.id));
                            true
                        }
                        None => {
                            s.show_error_toast(tr!("toast.link_open_failed"));
                            true
                        }
                    },
                    Err(error) => {
                        s.note_session_error(&error);
                        s.show_error_toast(tr!("toast.link_open_failed"));
                        true
                    }
                }
            },
        );
    }

    /// Cancels any pending song-link lookup and drops the linked-row highlight when the
    /// user or history moves to another page.
    pub(crate) fn leave_apple_link_context(&mut self) {
        self.link_seq = self.link_seq.wrapping_add(1);
        self.linked_album_song = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Load, Saved, ToastKind};
    use crate::backend::Backend;

    fn ready_app() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app
    }

    fn album_url(id: &str) -> String {
        format!("https://music.apple.com/us/album/name/{id}")
    }

    #[test]
    fn rune_open_url_hook_reaches_the_router() {
        let mut app = ready_app();
        let mut tx = Tx::default();
        on_open_url(
            &mut app,
            "https://music.apple.com/us/album/midnight/7?i=8",
            &mut tx,
        );
        assert_eq!(app.page, Page::Album("7".into()));
        assert_eq!(app.linked_album_song.as_deref(), Some("8"));
    }

    #[test]
    fn direct_links_route_album_song_artist_and_playlist() {
        let mut app = ready_app();
        assert!(app.links_ready);
        let mut tx = Tx::default();

        app.receive_external_url(
            "https://music.apple.com/us/album/midnight/42?i=77&l=en-GB",
            &mut tx,
        );
        assert_eq!(app.page, Page::Album("42".into()));
        assert_eq!(app.linked_album_song.as_deref(), Some("77"));

        // Mock track 170000000000 belongs to album-0.
        app.receive_external_url(
            "https://music.apple.com/us/song/track/170000000000",
            &mut tx,
        );
        assert_eq!(app.page, Page::Album("album-0".into()));
        assert_eq!(app.linked_album_song.as_deref(), Some("170000000000"));
        assert!(matches!(app.albums.get("album-0"), Some(Load::Ready(_))));

        app.receive_external_url("music://music.apple.com/gb/artist/name/99", &mut tx);
        assert_eq!(app.page, Page::Artist("99".into()));
        assert_eq!(app.linked_album_song, None);

        app.receive_external_url(
            "https://geo.music.apple.com/in/playlist/mix/pl.abc-123_X?uo=4",
            &mut tx,
        );
        assert_eq!(app.page, Page::Playlist("pl.abc-123_X".into()));
        assert_eq!(app.linked_album_song, None);
        assert_eq!(app.open_link, None);
    }

    #[test]
    fn pre_boot_links_wait_for_account_restore_and_the_queue_is_bounded() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        assert!(!app.links_ready);
        let mut tx = Tx::default();

        for id in 0..20 {
            app.receive_external_url(&album_url(&id.to_string()), &mut tx);
            assert_eq!(app.page, Page::Home, "startup link must be deferred");
        }
        assert_eq!(app.pending_apple_links.len(), MAX_PENDING_APPLE_LINKS);
        assert!(app.pending_apple_links.front().is_some_and(
            |link| matches!(link, AppleMusicLink::Album { id, .. } if id.as_str() == "4")
        ));

        app.boot();
        assert!(app.links_ready);
        assert!(app.pending_apple_links.is_empty());
        assert_eq!(app.page, Page::Album("19".into()));
    }

    #[test]
    fn deferred_song_link_routes_after_boot() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let mut tx = Tx::default();
        app.receive_external_url(
            "https://music.apple.com/us/song/track/170000000000",
            &mut tx,
        );
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.pending_apple_links.len(), 1);
        app.boot();
        assert_eq!(app.page, Page::Album("album-0".into()));
        assert_eq!(app.linked_album_song.as_deref(), Some("170000000000"));
    }

    #[test]
    fn invalid_links_do_not_route_restore_or_open_a_browser() {
        let mut app = ready_app();
        let restores = app.link_window_restores;
        let mut tx = Tx::default();
        for raw in [
            "https://music.apple.com.evil.example/us/album/x/42",
            "https://music.apple.com/us/album/x/..%2f..%2fme",
            "https://music.apple.com/us/album/x/42?i=../../me",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "",
        ] {
            app.receive_external_url(raw, &mut tx);
            assert_eq!(app.page, Page::Home, "{raw}");
            assert_eq!(app.open_link, None, "{raw}");
            assert_eq!(app.link_window_restores, restores, "{raw}");
            let toast = app.toast.as_ref().expect("error toast");
            assert_eq!(toast.kind, ToastKind::Error);
            assert_eq!(toast.text, tr!("toast.link_invalid"));
            if !raw.is_empty() {
                assert!(!toast.text.contains(raw));
            }
        }
    }

    #[test]
    fn music_video_links_are_unsupported_in_app_and_never_launch_the_browser() {
        let mut app = ready_app();
        let restores = app.link_window_restores;
        let mut tx = Tx::default();
        app.receive_external_url(
            "https://music.apple.com/us/music-video/shake-it-off/9",
            &mut tx,
        );
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.open_link, None);
        assert_eq!(app.link_window_restores, restores + 1);
        let toast = app.toast.as_ref().expect("unsupported toast");
        assert_eq!(toast.kind, ToastKind::Error);
        assert_eq!(toast.text, tr!("toast.link_unsupported"));
    }

    #[test]
    fn running_link_restores_the_window_and_leaves_mini_player() {
        let mut app = ready_app();
        app.mini.active = true;
        let restores = app.link_window_restores;
        let mut tx = Tx::default();
        app.receive_external_url("https://music.apple.com/us/playlist/mix/pl.abc123", &mut tx);
        assert_eq!(app.link_window_restores, restores + 1);
        assert!(
            !app.mini.active,
            "a routed page must not stay behind MiniPlayer"
        );
        assert_eq!(app.page, Page::Playlist("pl.abc123".into()));
        assert_eq!(app.open_link, None);
    }

    #[test]
    fn offline_uncached_song_link_reports_offline_without_a_request() {
        let mut app = ready_app();
        app.offline_mode = true;
        let mut tx = Tx::default();
        app.receive_external_url(
            "https://music.apple.com/us/song/track/170000000000",
            &mut tx,
        );
        assert_eq!(app.page, Page::Home);
        let toast = app.toast.as_ref().expect("offline toast");
        assert_eq!(toast.kind, ToastKind::Error);
        assert_eq!(toast.text, tr!("toast.link_offline"));
    }

    #[test]
    fn ordinary_navigation_clears_linked_album_song_and_cancels_link_context() {
        let mut app = ready_app();
        let mut tx = Tx::default();
        app.receive_external_url("https://music.apple.com/us/album/midnight/42?i=77", &mut tx);
        assert_eq!(app.linked_album_song.as_deref(), Some("77"));
        app.go(Page::Home);
        assert_eq!(app.linked_album_song, None);
        app.receive_external_url("https://music.apple.com/us/album/midnight/42?i=77", &mut tx);
        assert_eq!(app.linked_album_song.as_deref(), Some("77"));
        app.go_back();
        assert_eq!(app.linked_album_song, None);
    }
}
