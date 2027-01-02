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
                // Even a cold-launch link queued until account restore must restore and focus
                // the existing window immediately; routing itself waits for `links_ready`.
                self.bring_window_forward(tx);
                self.accept_apple_link(link, tx);
            }
            Err(LinkError::Unsupported) => {
                self.bring_window_forward(tx);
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
    /// destinations retained within the bounded queue. Before routing, they get the same
    /// non-destructive window preparation as links received after startup.
    pub(crate) fn finish_apple_link_startup(&mut self, tx: &mut Tx) {
        self.links_ready = true;
        let pending = std::mem::take(&mut self.pending_apple_links);
        if pending.is_empty() {
            return;
        }
        self.prepare_link_window(tx);
        for link in pending {
            self.route_apple_link(link);
        }
    }

    fn prepare_link_window(&mut self, tx: &mut Tx) {
        if self.mini.active {
            self.set_miniplayer(false, tx);
        }
        // Never dismiss first-run setup or cancel its FairPlay download for a link. Setup
        // stays in front, and routing only changes the page behind it until setup finishes
        // or the user explicitly chooses "Not now".
        self.clear_link_overlays();
        self.cancel_gestures(tx);
        tx.cancel_pointer();
    }

    /// Drops transient UI that belonged to the previous view before a valid external link
    /// navigates. This only dismisses overlays and gestures; it never confirms a pending
    /// confirmation (such as playlist deletion), discards unsaved playlist drafts, or
    /// performs any destructive action.
    fn clear_link_overlays(&mut self) {
        self.menu = None;
        self.playlist_menu = None;
        self.sort_menu = None;
        self.playlist_sort_open = false;
        self.output_picker_open = false;
        self.quality_popover_open = false;
        self.lyrics_options_open = false;
        self.font_menu = None;
        self.eq_open = false;
        self.eq_preset_menu_open = false;
        self.eq_drag = None;
        self.upi_open = false;
        if self.asks_for_support() {
            self.close_support_prompt();
        }
        self.info_sheet = None;
        self.duplicates = None;
        self.delete_playlist_prompt = None;
        self.add_playlist = None;
        // Keep `new_playlist` and `smart_playlist_editor` open: they hold unsaved text,
        // attached tracks and rules that routing a link must not discard.
        self.row_drag = None;
        self.row_drag_settle = None;
        self.queue_drag = None;
        self.playlist_drag = None;
        self.artwork_flights = None;
        self.sidebar_overlay = false;
        self.search_focused = false;
        self.suggestion_cursor = None;
        self.toast = None;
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
                self.linked_album_reveal = false;
                self.go(Page::Playlist(id));
            }
            AppleMusicLink::Artist(id) => {
                self.linked_album_song = None;
                self.linked_album_reveal = false;
                self.go(Page::Artist(id));
            }
            AppleMusicLink::Song(id) => self.open_apple_song(id),
        }
    }

    /// Opens an album and marks the song named by a link's `?i=` query (or resolved from
    /// a song link). Ordinary navigation clears the marker.
    pub(crate) fn open_linked_album(&mut self, album_id: String, song: Option<String>) {
        self.linked_album_song = None;
        self.linked_album_reveal = false;
        self.go(Page::Album(album_id));
        self.linked_album_reveal = song.is_some();
        self.linked_album_song = song;
    }

    fn open_apple_song(&mut self, id: String) {
        self.linked_album_song = None;
        self.linked_album_reveal = false;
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
        self.linked_album_reveal = false;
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
    fn pre_ready_link_restores_and_prepares_window_without_confirming_deletion() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let made = app
            .be
            .catalog
            .create_library_playlist(
                "Keep me",
                None,
                &[lyra_core::Track {
                    id: "keep".into(),
                    title: "Keep".into(),
                    ..Default::default()
                }],
            )
            .unwrap();
        let id = made.id.clone();
        app.load_library_playlists();
        app.load_playlist(&id);
        app.go(Page::Playlist(id.clone()));
        app.open_delete_playlist(&id);
        app.mini.active = true;
        app.menu = Some(crate::ui::menu::OpenMenu {
            target: crate::ui::menu::MenuTarget::Playlist(id.clone()),
            anchor: "pl-menu".into(),
        });
        app.search_focused = true;
        let restores = app.link_window_restores;
        let mut tx = Tx::default();

        app.receive_external_url("https://music.apple.com/us/album/midnight/42", &mut tx);
        assert_eq!(
            app.link_window_restores,
            restores + 1,
            "a valid link restores the window before startup routing is ready"
        );
        assert_eq!(app.page, Page::Playlist(id.clone()));

        app.boot();
        assert!(app.links_ready);
        assert_eq!(app.page, Page::Album("42".into()));
        assert!(
            !app.mini.active,
            "startup link preparation leaves MiniPlayer"
        );
        assert!(app.menu.is_none());
        assert!(app.delete_playlist_prompt.is_none());
        assert!(!app.search_focused);
        assert!(
            app.playlists.contains_key(&id),
            "startup link preparation must not confirm a pending playlist deletion"
        );
        assert!(!app.is_playlist_write_pending(&id));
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
    fn cold_unsupported_link_restores_miniplayer_for_its_error_toast() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.mini.active = true;
        assert!(!app.links_ready);
        let restores = app.link_window_restores;
        let mut tx = Tx::default();

        app.receive_external_url(
            "https://music.apple.com/us/music-video/shake-it-off/9",
            &mut tx,
        );

        assert_eq!(
            app.link_window_restores,
            restores + 1,
            "an unsupported cold link still restores and focuses the window"
        );
        assert!(
            app.mini.active,
            "the unsupported link leaves MiniPlayer as-is"
        );
        assert_eq!(app.page, Page::Home);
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
    fn valid_external_link_clears_stale_overlays_without_confirming_deletion_or_dropping_drafts() {
        use crate::app::RowDrag;
        use crate::ui::add_playlist::AddPlaylistMenu;
        use crate::ui::menu::{MenuTarget, OpenMenu, QueueDrag};
        use crate::ui::new_playlist::NewPlaylistEditor;

        let mut app = ready_app();
        let made = app
            .be
            .catalog
            .create_library_playlist(
                "Keep me",
                None,
                &[lyra_core::Track {
                    id: "keep".into(),
                    title: "Keep".into(),
                    ..Default::default()
                }],
            )
            .unwrap();
        let id = made.id.clone();
        app.load_library_playlists();
        app.load_playlist(&id);
        app.go(Page::Playlist(id.clone()));
        app.open_delete_playlist(&id);
        assert!(app.delete_playlist_prompt.is_some());
        app.lib_songs = crate::app::Load::Ready(vec![lyra_core::Track {
            id: "dup".into(),
            title: "Duplicate".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            ..Default::default()
        }]);
        app.open_library_duplicates();
        assert!(app.duplicates.is_some());

        app.menu = Some(OpenMenu {
            target: MenuTarget::Playlist(id.clone()),
            anchor: "pl-menu".into(),
        });
        app.playlist_menu = Some(crate::app::PlaylistMenu {
            id: id.clone(),
            anchor: "pl-menu".into(),
        });
        app.new_playlist = Some(NewPlaylistEditor {
            name: rune::TextEdit::new("Draft"),
            description: rune::TextEdit::new(""),
            tracks: Vec::new(),
        });
        app.add_playlist = Some(AddPlaylistMenu {
            anchor: "add-pl".into(),
            tracks: Vec::new(),
        });
        app.smart_playlist_editor = Some(crate::app::SmartPlaylistEditor::new_empty());
        app.info_sheet = Some(crate::app::TrackInfoSheet {
            track: lyra_core::Track::default(),
            loading: true,
            album_tracks: None,
            album_copyright: None,
        });
        app.row_drag = Some(RowDrag {
            playlist: id.clone(),
            tracks: std::rc::Rc::from([String::from("keep")]),
            from: 0,
            to: 0,
            dy: 0.0,
            start_scroll_y: 0.0,
            armed: true,
            auto_scroll_at: 0.0,
        });
        app.queue_drag = Some(QueueDrag {
            dy: 0.0,
            from: 0,
            to: 0,
            id: "keep".into(),
        });
        app.playlist_drag = Some(crate::app::PlaylistDrag {
            id: id.clone(),
            origin: 0,
            applied: 0,
            dy: 10.0,
        });
        app.sort_menu = Some(crate::app::LibTab::Songs);
        app.playlist_sort_open = true;
        app.output_picker_open = true;
        app.quality_popover_open = true;
        app.lyrics_options_open = true;
        app.eq_open = true;
        app.eq_preset_menu_open = true;
        app.eq_drag = Some((1.0, 2.0, true));
        app.upi_open = true;
        app.sidebar_overlay = true;
        app.fullscreen = true;
        app.search_focused = true;
        app.suggestion_cursor = Some(1);
        app.artwork_flights = Some(std::collections::HashSet::from([String::from("flight")]));

        let mut tx = Tx::default();
        app.receive_external_url("https://music.apple.com/us/album/midnight/42?i=77", &mut tx);

        assert_eq!(app.page, Page::Album("42".into()));
        assert_eq!(app.linked_album_song.as_deref(), Some("77"));
        assert!(app.menu.is_none());
        assert!(app.playlist_menu.is_none());
        assert!(app.delete_playlist_prompt.is_none());
        assert_eq!(
            app.new_playlist
                .as_ref()
                .expect("new-playlist draft")
                .name
                .text,
            "Draft"
        );
        assert!(app.add_playlist.is_none());
        assert!(app.smart_playlist_editor.is_some());
        assert!(app.info_sheet.is_none());
        assert!(app.duplicates.is_none());
        assert!(app.row_drag.is_none());
        assert!(app.row_drag_settle.is_none());
        assert!(app.queue_drag.is_none());
        assert!(app.playlist_drag.is_none());
        assert!(app.sort_menu.is_none());
        assert!(!app.playlist_sort_open);
        assert!(!app.output_picker_open);
        assert!(!app.quality_popover_open);
        assert!(!app.lyrics_options_open);
        assert!(!app.eq_open);
        assert!(!app.eq_preset_menu_open);
        assert!(app.eq_drag.is_none());
        assert!(!app.upi_open);
        assert!(!app.sidebar_overlay);
        assert!(!app.fullscreen);
        assert!(!app.search_focused);
        assert!(app.suggestion_cursor.is_none());
        assert!(app.artwork_flights.is_none());
        assert!(app.toast.is_none());
        assert!(
            app.playlists.contains_key(&id),
            "clearing a delete confirmation must not delete the playlist"
        );
        assert!(
            !app.is_playlist_write_pending(&id),
            "link routing must not start a playlist delete write"
        );
    }

    #[test]
    fn deep_link_during_first_run_download_keeps_setup_and_download_intact() {
        let mut app = ready_app();
        let progress = crate::setup::Shared::default();
        app.settings.runtime_missing = true;
        app.settings.installing = true;
        app.settings.install = Some(progress.clone());
        assert!(crate::ui::first_run::shows(&app));

        let mut tx = Tx::default();
        app.receive_external_url("https://music.apple.com/us/album/midnight/42?i=77", &mut tx);

        assert_eq!(app.page, Page::Album("42".into()));
        assert_eq!(app.linked_album_song.as_deref(), Some("77"));
        assert!(
            !app.settings.setup_dismissed,
            "a deep link must not dismiss first-run setup"
        );
        assert!(
            !progress
                .cancelled
                .load(std::sync::atomic::Ordering::Acquire),
            "a deep link must not cancel the running FairPlay download"
        );
        assert!(app.settings.runtime_missing);
        assert!(app.settings.installing);
        assert!(app.settings.install.is_some());
        assert!(crate::ui::first_run::shows(&app));
    }

    #[test]
    fn cold_deferred_link_during_first_run_setup_keeps_setup_and_download_intact() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let progress = crate::setup::Shared::default();
        app.settings.runtime_missing = true;
        app.settings.installing = true;
        app.settings.install = Some(progress.clone());
        let mut tx = Tx::default();

        app.receive_external_url("https://music.apple.com/us/album/midnight/42", &mut tx);
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.pending_apple_links.len(), 1);
        assert!(!app.settings.setup_dismissed);
        assert!(
            !progress
                .cancelled
                .load(std::sync::atomic::Ordering::Acquire)
        );

        app.boot();
        assert_eq!(app.page, Page::Album("42".into()));
        assert!(
            !app.settings.setup_dismissed,
            "a cold launch link must not dismiss first-run setup"
        );
        assert!(
            !progress
                .cancelled
                .load(std::sync::atomic::Ordering::Acquire),
            "a cold launch link must not cancel the running FairPlay download"
        );
        assert!(crate::ui::first_run::shows(&app));
    }

    #[test]
    fn valid_link_preserves_unsaved_new_playlist_draft() {
        use crate::ui::new_playlist::NewPlaylistEditor;

        let mut app = ready_app();
        app.new_playlist = Some(NewPlaylistEditor {
            name: rune::TextEdit::new("Road trip"),
            description: rune::TextEdit::new("Keep this description"),
            tracks: vec![lyra_core::Track {
                id: "keep".into(),
                title: "Keep".into(),
                ..Default::default()
            }],
        });
        let mut tx = Tx::default();

        app.receive_external_url("https://music.apple.com/us/album/midnight/42", &mut tx);

        assert_eq!(app.page, Page::Album("42".into()));
        let editor = app
            .new_playlist
            .as_ref()
            .expect("new-playlist draft preserved");
        assert_eq!(editor.name.text, "Road trip");
        assert_eq!(editor.description.text, "Keep this description");
        assert_eq!(editor.tracks.len(), 1);
        assert_eq!(editor.tracks[0].id, "keep");
    }

    #[test]
    fn valid_link_preserves_unsaved_smart_playlist_draft() {
        let mut app = ready_app();
        let mut editor = crate::app::SmartPlaylistEditor::new_empty();
        editor.name = rune::TextEdit::new("Late night");
        editor.rules[0].value = rune::TextEdit::new("Jazz");
        app.smart_playlist_editor = Some(editor);
        let mut tx = Tx::default();

        app.receive_external_url("https://music.apple.com/us/album/midnight/42", &mut tx);

        assert_eq!(app.page, Page::Album("42".into()));
        let editor = app
            .smart_playlist_editor
            .as_ref()
            .expect("smart-playlist draft preserved");
        assert_eq!(editor.name.text, "Late night");
        assert_eq!(editor.rules.len(), 1);
        assert_eq!(editor.rules[0].value.text, "Jazz");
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
