//! Account library pins: ordered playlists and library songs on Apple's servers.
//!
//! Writes answer 202 Accepted and apply asynchronously. Every mutation therefore refreshes
//! the full pins list immediately and only commits when the fresh snapshot confirms it;
//! otherwise the optimistic sidebar/menu state is rolled back and the failure is exposed.
//! Local playlist ordering, Smart Playlists and download pins stay on this computer.

use std::collections::{HashMap, HashSet};

use lyra_core::{Error, LibraryPin, LibraryPinKind, Track};

use super::{Load, Lyra};
use crate::backend::Backend;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlaylistPinAction {
    Pin,
    Unpin,
    Move,
}

#[derive(Clone, Debug)]
pub(super) struct PendingPlaylistPin {
    token: u64,
    id: String,
    title: String,
    action: PlaylistPinAction,
    before_pins: Vec<String>,
    before_positions: HashMap<String, String>,
}

fn playlist_pin_ids(pins: &[LibraryPin]) -> Vec<String> {
    pins.iter()
        .filter(|pin| pin.kind == LibraryPinKind::Playlist)
        .map(|pin| pin.id.clone())
        .collect()
}

fn has_song_pin(pins: &[LibraryPin], id: &str) -> bool {
    pins.iter()
        .any(|pin| pin.kind == LibraryPinKind::Song && pin.id == id)
}

fn direct_library_song_id(track: &Track) -> Option<String> {
    let cloud = track.cloud_id.as_deref().map(str::trim);
    if let Some(id) = cloud.filter(|id| id.starts_with("i.") && id.len() > 2) {
        return Some(id.to_string());
    }
    let id = track.id.trim();
    (id.starts_with("i.") && id.len() > 2).then(|| id.to_string())
}

fn same_song(a: &Track, b: &Track) -> bool {
    let a_id = a.id.trim();
    let b_id = b.id.trim();
    if !a_id.is_empty() && a_id == b_id {
        return true;
    }
    match (
        a.cloud_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty()),
        b.cloud_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty()),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

impl Lyra {
    /// Whether this signed-in catalog can genuinely read and change account pins.
    pub(super) fn uses_server_pins(&self) -> bool {
        self.be.catalog.supports_library_pins()
            && !self.offline_mode
            && (self.be.mock || self.settings.creds.signed_in())
    }

    fn playlist_pin_title(&self, id: &str) -> String {
        if let Some(Load::Ready(playlist)) = self.playlists.get(id)
            && !playlist.title.trim().is_empty()
        {
            return playlist.title.clone();
        }
        if let Some(list) = self.lib_playlists.ready()
            && let Some(playlist) = list.iter().find(|playlist| playlist.id == id)
            && !playlist.title.trim().is_empty()
        {
            return playlist.title.clone();
        }
        id.to_string()
    }

    fn bump_pin_revision(&mut self) {
        self.pin_revision = self.pin_revision.wrapping_add(1);
        self.lib_view_cache.get_mut().clear();
    }

    /// Applies a fresh complete pin snapshot from Apple.
    ///
    /// A playlist pin mutation in flight keeps its optimistic order until its own write
    /// refreshes and confirms or rolls it back. Song pins with an in-flight write keep
    /// their optimistic state too.
    fn apply_library_pins(&mut self, pins: Vec<LibraryPin>) -> bool {
        let mut playlist_ids = Vec::new();
        let mut positions = HashMap::new();
        let mut songs = HashSet::new();
        for pin in pins {
            let id = pin.id.trim();
            if id.is_empty() {
                continue;
            }
            match pin.kind {
                LibraryPinKind::Playlist => {
                    if !playlist_ids.iter().any(|have| have == id) {
                        playlist_ids.push(id.to_string());
                        if let Some(position) = pin
                            .position_uuid
                            .as_deref()
                            .map(str::trim)
                            .filter(|position| !position.is_empty())
                        {
                            positions.insert(id.to_string(), position.to_string());
                        }
                    }
                }
                LibraryPinKind::Song => {
                    songs.insert(id.to_string());
                }
            }
        }
        for id in self.song_pin_pending.keys() {
            if self.song_pins.contains(id) {
                songs.insert(id.clone());
            } else {
                songs.remove(id);
            }
        }

        let mut changed = false;
        if self.playlist_pin_pending.is_none() {
            if self.pinned_playlists != playlist_ids {
                self.pinned_playlists = playlist_ids;
                self.playlist_order_cache.get_mut().clear();
                self.save_soon();
                changed = true;
            }
            if self.playlist_pin_positions != positions {
                self.playlist_pin_positions = positions;
                changed = true;
            }
        }
        if self.song_pins != songs {
            self.song_pins = songs;
            changed = true;
        }
        if changed {
            self.bump_pin_revision();
        }
        changed
    }

    /// Reads the complete paged account pin list, keeping existing state on failure.
    pub fn hydrate_library_pins(&mut self) {
        if !self.uses_server_pins() || !self.can_spawn() {
            return;
        }
        self.pin_hydrate_seq = self.pin_hydrate_seq.wrapping_add(1);
        let seq = self.pin_hydrate_seq;
        let epoch = self.catalog_gen;
        self.spawn(
            "library pins",
            move |be| be.catalog.library_pins(),
            move |s, result| s.finish_library_pin_hydration(epoch, seq, result),
        );
    }

    fn finish_library_pin_hydration(
        &mut self,
        epoch: u64,
        seq: u64,
        result: lyra_core::Result<Vec<LibraryPin>>,
    ) -> bool {
        if epoch != self.catalog_gen || seq != self.pin_hydrate_seq {
            return false;
        }
        match result {
            Ok(pins) => self.apply_library_pins(pins),
            Err(err) => {
                log::debug!("library pins hydration unavailable: {err}");
                false
            }
        }
    }

    #[cfg(test)]
    fn is_playlist_pin_pending(&self, id: &str) -> bool {
        self.playlist_pin_pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
    }

    fn begin_playlist_pin(
        &mut self,
        id: &str,
        title: String,
        action: PlaylistPinAction,
        before_pins: Vec<String>,
        before_positions: HashMap<String, String>,
    ) -> u64 {
        self.playlist_pin_seq = self.playlist_pin_seq.wrapping_add(1);
        let token = self.playlist_pin_seq;
        self.playlist_pin_pending = Some(PendingPlaylistPin {
            token,
            id: id.to_string(),
            title,
            action,
            before_pins,
            before_positions,
        });
        token
    }

    fn spawn_playlist_pin_write<W, C>(&mut self, token: u64, write: W, confirm: C)
    where
        W: FnOnce(&Backend) -> lyra_core::Result<()> + Send + 'static,
        C: FnOnce(&[LibraryPin]) -> bool + Send + 'static,
    {
        self.spawn_account_change(
            "pin playlist",
            tr!("toast.playlist_pin_failed"),
            move |be, epoch| {
                epoch.request(move || write(be))?;
                let pins = epoch.request(|| be.catalog.library_pins())?;
                if confirm(&pins) {
                    Ok(pins)
                } else {
                    Err(Error::NotConfirmed)
                }
            },
            move |s, pins| s.finish_playlist_pin_success(token, pins),
            move |s, _| s.finish_playlist_pin_failure(token),
        );
    }

    pub(super) fn toggle_server_playlist_pin(&mut self, id: &str) {
        if self.playlist_pin_pending.is_some() {
            self.show_info_toast(tr!("playlist.pin_busy"));
            return;
        }
        let before_pins = self.pinned_playlists.clone();
        let before_positions = self.playlist_pin_positions.clone();
        let pinned = !before_pins.iter().any(|pinned| pinned == id);
        let mut expected = before_pins.clone();
        if pinned {
            if !expected.iter().any(|existing| existing == id) {
                expected.push(id.to_string());
            }
        } else {
            expected.retain(|existing| existing != id);
        }
        let title = self.playlist_pin_title(id);
        let action = if pinned {
            PlaylistPinAction::Pin
        } else {
            PlaylistPinAction::Unpin
        };
        let token = self.begin_playlist_pin(id, title, action, before_pins, before_positions);
        self.pinned_playlists = expected;
        self.playlist_order_cache.get_mut().clear();
        self.bump_pin_revision();
        let target = id.to_string();
        let confirm_id = id.to_string();
        self.spawn_playlist_pin_write(
            token,
            move |be| be.catalog.set_playlist_pinned(&target, pinned),
            move |pins| {
                let present = pins
                    .iter()
                    .any(|pin| pin.kind == LibraryPinKind::Playlist && pin.id == confirm_id);
                present == pinned
            },
        );
    }

    pub(super) fn move_server_playlist_pin(&mut self, id: &str, delta: i32) {
        if self.playlist_pin_pending.is_some() {
            self.show_info_toast(tr!("playlist.pin_busy"));
            return;
        }
        let before_pins = self.pinned_playlists.clone();
        let before_positions = self.playlist_pin_positions.clone();
        let mut expected = before_pins.clone();
        let Some(from) = expected.iter().position(|pinned| pinned == id) else {
            return;
        };
        let to = (from as i32 + delta).clamp(0, expected.len() as i32 - 1) as usize;
        if from == to {
            return;
        }
        let moved = expected.remove(from);
        expected.insert(to, moved);
        let after = if to == 0 {
            "top".to_string()
        } else {
            let Some(position) = before_positions
                .get(&expected[to - 1])
                .map(String::as_str)
                .map(str::trim)
                .filter(|position| !position.is_empty())
            else {
                self.show_error_toast(tr!("playlist.pin_order_unavailable"));
                return;
            };
            position.to_string()
        };
        let title = self.playlist_pin_title(id);
        let token = self.begin_playlist_pin(
            id,
            title,
            PlaylistPinAction::Move,
            before_pins,
            before_positions,
        );
        self.pinned_playlists = expected.clone();
        self.playlist_order_cache.get_mut().clear();
        self.bump_pin_revision();
        let target = id.to_string();
        let after_write = after.clone();
        self.spawn_playlist_pin_write(
            token,
            move |be| be.catalog.move_playlist_pin(&target, &after_write),
            move |pins| playlist_pin_ids(pins) == expected,
        );
    }

    fn finish_playlist_pin_success(&mut self, token: u64, pins: Vec<LibraryPin>) {
        if self
            .playlist_pin_pending
            .as_ref()
            .map(|pending| pending.token)
            != Some(token)
        {
            return;
        }
        let Some(pending) = self.playlist_pin_pending.take() else {
            return;
        };
        self.apply_library_pins(pins);
        let title = pending.title;
        match pending.action {
            PlaylistPinAction::Pin => self.show_toast(tr!("playlist.pinned", title = title)),
            PlaylistPinAction::Unpin => self.show_toast(tr!("playlist.unpinned", title = title)),
            PlaylistPinAction::Move => self.show_toast(tr!("playlist.pin_moved", title = title)),
        }
    }

    fn finish_playlist_pin_failure(&mut self, token: u64) {
        let Some(pending) = self.playlist_pin_pending.as_ref() else {
            return;
        };
        if pending.token != token {
            return;
        }
        let Some(pending) = self.playlist_pin_pending.take() else {
            return;
        };
        self.pinned_playlists = pending.before_pins;
        self.playlist_pin_positions = pending.before_positions;
        self.playlist_order_cache.get_mut().clear();
        self.bump_pin_revision();
        self.save_soon();
    }

    // ── Library song pins ───────────────────────────────────────────────────

    /// The resolved `i.*` library ID used for song pins.
    ///
    /// Catalog tracks carry their library identity in `cloud_id`; when a caller only has a
    /// catalog ID, loaded library songs and playlists are searched for the matching song.
    pub fn song_pin_id(&self, track: &Track) -> Option<String> {
        if let Some(id) = direct_library_song_id(track) {
            return Some(id);
        }
        if let Some(songs) = self.lib_songs.ready() {
            for song in songs {
                if same_song(track, song)
                    && let Some(id) = direct_library_song_id(song)
                {
                    return Some(id);
                }
            }
        }
        for load in self.playlists.values() {
            if let Load::Ready(playlist) = load {
                for song in &playlist.tracks {
                    if same_song(track, song)
                        && let Some(id) = direct_library_song_id(song)
                    {
                        return Some(id);
                    }
                }
            }
        }
        None
    }

    pub fn song_pin_available(&self, track: &Track) -> bool {
        self.be.catalog.supports_library_pins() && self.song_pin_id(track).is_some()
    }

    pub fn is_song_pinned(&self, track: &Track) -> bool {
        self.song_pin_id(track)
            .is_some_and(|id| self.song_pins.contains(&id))
    }

    pub fn is_song_pin_pending(&self, track: &Track) -> bool {
        self.song_pin_id(track)
            .is_some_and(|id| self.song_pin_pending.contains_key(&id))
    }

    pub fn can_toggle_song_pin(&self, track: &Track) -> bool {
        self.song_pin_available(track) && !self.offline_mode && !self.is_song_pin_pending(track)
    }

    pub fn toggle_song_pin(&mut self, track: &Track) {
        let Some(id) = self.song_pin_id(track) else {
            return;
        };
        if !self.be.catalog.supports_library_pins() {
            return;
        }
        if self.offline_mode {
            self.show_info_toast(tr!("toast.pins_offline"));
            return;
        }
        if !self.can_spawn() || self.song_pin_pending.contains_key(&id) {
            return;
        }
        let before = self.song_pins.contains(&id);
        let desired = !before;
        self.song_pin_seq = self.song_pin_seq.wrapping_add(1);
        let token = self.song_pin_seq;
        self.song_pin_pending.insert(id.clone(), token);
        if desired {
            self.song_pins.insert(id.clone());
        } else {
            self.song_pins.remove(&id);
        }
        self.bump_pin_revision();
        let target = id.clone();
        let confirm_id = id.clone();
        self.spawn_account_change(
            "pin song",
            tr!("toast.song_pin_failed"),
            move |be, epoch| {
                epoch.request(|| be.catalog.set_song_pinned(&target, desired))?;
                let pins = epoch.request(|| be.catalog.library_pins())?;
                if has_song_pin(&pins, &confirm_id) == desired {
                    Ok(pins)
                } else {
                    Err(Error::NotConfirmed)
                }
            },
            {
                let id = id.clone();
                let title = track.title.clone();
                move |s, pins| s.finish_song_pin_success(&id, token, pins, &title, desired)
            },
            move |s, _| s.finish_song_pin_failure(&id, token, before),
        );
    }

    fn finish_song_pin_success(
        &mut self,
        id: &str,
        token: u64,
        pins: Vec<LibraryPin>,
        title: &str,
        desired: bool,
    ) {
        if self.song_pin_pending.get(id).copied() != Some(token) {
            return;
        }
        self.song_pin_pending.remove(id);
        self.apply_library_pins(pins);
        if desired {
            self.show_toast(tr!("toast.song_pinned", title = title));
        } else {
            self.show_toast(tr!("toast.song_unpinned", title = title));
        }
    }

    fn finish_song_pin_failure(&mut self, id: &str, token: u64, before: bool) {
        if self.song_pin_pending.get(id).copied() != Some(token) {
            return;
        }
        self.song_pin_pending.remove(id);
        if before {
            self.song_pins.insert(id.to_string());
        } else {
            self.song_pins.remove(id);
        }
        self.bump_pin_revision();
    }

    /// Drops server pin state for a playlist deleted from the account.
    pub(super) fn forget_playlist_pin(&mut self, id: &str) {
        let changed = self.pinned_playlists.iter().any(|pinned| pinned == id)
            || self.playlist_pin_positions.contains_key(id)
            || self
                .playlist_pin_pending
                .as_ref()
                .is_some_and(|pending| pending.id == id);
        self.pinned_playlists.retain(|pinned| pinned != id);
        self.playlist_pin_positions.remove(id);
        if self
            .playlist_pin_pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
        {
            self.playlist_pin_pending = None;
        }
        if changed {
            self.playlist_order_cache.get_mut().clear();
            self.bump_pin_revision();
        }
    }

    /// Clears account-bound pin writes and optimistic state when the account changes.
    pub(super) fn reset_pin_state_for_account(&mut self) {
        if let Some(pending) = self.playlist_pin_pending.take() {
            self.pinned_playlists = pending.before_pins;
            self.playlist_pin_positions = pending.before_positions;
        } else {
            self.playlist_pin_positions.clear();
        }
        self.playlist_pin_seq = self.playlist_pin_seq.wrapping_add(1);
        self.song_pins.clear();
        self.song_pin_pending.clear();
        self.song_pin_seq = self.song_pin_seq.wrapping_add(1);
        self.pin_hydrate_seq = self.pin_hydrate_seq.wrapping_add(1);
        self.playlist_order_cache.get_mut().clear();
        self.bump_pin_revision();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Saved, ToastKind};
    use crate::backend::Backend;

    fn app() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app
    }

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            ..Track::default()
        }
    }

    #[test]
    fn hydration_replaces_pins_in_server_order_and_preserves_local_order_and_downloads() {
        let mut app = app();
        let catalog = app.be.catalog.clone();
        catalog.set_playlist_pinned("pl-2", true).unwrap();
        catalog.set_playlist_pinned("pl-0", true).unwrap();
        catalog.set_song_pinned("i.lib1", true).unwrap();
        app.lib_playlists = Load::Ready(catalog.library_playlists().unwrap());
        // Local-only unpinned sidebar order stays separate from account pins.
        app.playlist_order = vec!["pl-4".into(), "pl-3".into()];
        let local_order = app.playlist_order.clone();
        let downloads_before = app.downloads.collections.ready().cloned();
        app.defer_spawns = false;
        app.hydrate_library_pins();

        assert_eq!(app.pinned_playlists, ["pl-2", "pl-0"]);
        assert!(app.is_playlist_pinned("pl-2"));
        assert!(!app.is_playlist_pinned("pl-1"));
        assert_eq!(app.playlist_order, local_order);
        assert_eq!(app.downloads.collections.ready().cloned(), downloads_before);
        assert!(app.song_pins.contains("i.lib1"));
        assert_eq!(
            app.ordered_playlists()
                .iter()
                .take(2)
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["pl-2", "pl-0"]
        );
        assert_eq!(
            app.playlist_pin_positions.get("pl-2").map(String::as_str),
            Some("pin-pos-0001")
        );
    }

    #[test]
    fn playlist_pin_toggle_posts_then_refreshes_and_rolls_back_on_unconfirmed_202() {
        let mut app = app();
        let made = app
            .be
            .catalog
            .create_library_playlist("Mix", None, &[])
            .unwrap();
        let id = made.id.clone();
        app.toggle_playlist_pin(&id);
        assert!(app.is_playlist_pinned(&id));
        assert_eq!(app.pinned_playlists, std::slice::from_ref(&id));
        assert!(!app.is_playlist_pin_pending(&id));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("pinned"))
        );

        app.toggle_playlist_pin(&id);
        assert!(!app.is_playlist_pinned(&id));
        assert!(app.pinned_playlists.is_empty());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Unpinned"))
        );

        // Accepted 202 that a fresh pins read does not show rolls back and exposes failure.
        let pending = app
            .be
            .catalog
            .create_library_playlist(lyra_core::mock::FAIL_PLAYLIST_PIN_PENDING, None, &[])
            .unwrap();
        app.toggle_playlist_pin(&pending.id);
        assert!(!app.is_playlist_pinned(&pending.id));
        assert!(!app.is_playlist_pin_pending(&pending.id));
        let toast = app.toast.as_ref().expect("failure exposed");
        assert_eq!(toast.kind, ToastKind::Error);
        assert!(
            toast.text.contains("Couldn't confirm") || toast.text.contains("confirmed this change")
        );
        assert!(
            !app.be
                .catalog
                .library_pins()
                .unwrap()
                .iter()
                .any(|p| p.id == pending.id)
        );

        // Hard write failures also roll back and expose.
        let failed = app
            .be
            .catalog
            .create_library_playlist(lyra_core::mock::FAIL_PLAYLIST_PIN, None, &[])
            .unwrap();
        app.toggle_playlist_pin(&failed.id);
        assert!(!app.is_playlist_pinned(&failed.id));
        assert_eq!(app.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error));
        assert!(!app.is_playlist_pin_pending(&failed.id));
    }

    #[test]
    fn moving_pinned_playlists_uses_position_uuids_and_rolls_back_bad_moves() {
        let mut app = app();
        app.toggle_playlist_pin("pl-0");
        app.toggle_playlist_pin("pl-1");
        app.toggle_playlist_pin("pl-2");
        assert_eq!(app.pinned_playlists, ["pl-0", "pl-1", "pl-2"]);
        let positions = app.playlist_pin_positions.clone();
        assert!(positions.contains_key("pl-2"));

        // Up uses after=top.
        app.move_playlist("pl-2", -1);
        assert_eq!(app.pinned_playlists, ["pl-0", "pl-2", "pl-1"]);
        assert_eq!(
            app.be.catalog.library_pins().unwrap()[0].id.as_str(),
            "pl-0"
        );
        assert_eq!(
            app.be.catalog.library_pins().unwrap()[1].id.as_str(),
            "pl-2"
        );

        // Down uses the position UUID of the pin it now follows.
        app.move_playlist("pl-0", 1);
        assert_eq!(app.pinned_playlists, ["pl-2", "pl-0", "pl-1"]);
        assert_eq!(
            app.be
                .catalog
                .library_pins()
                .unwrap()
                .iter()
                .filter(|p| p.kind == LibraryPinKind::Playlist)
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["pl-2", "pl-0", "pl-1"]
        );

        // Missing position metadata refuses to guess an after target.
        let before = app.pinned_playlists.clone();
        app.playlist_pin_positions.remove("pl-2");
        let toast_before = app.toast.clone();
        app.move_playlist("pl-1", -1);
        assert_eq!(app.pinned_playlists, before);
        assert_ne!(app.toast, toast_before);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("position"))
        );

        // A deferred 202 blocks concurrent pin writes until the refresh settles.
        app.playlist_pin_positions = positions;
        app.defer_spawns = true;
        app.move_playlist("pl-0", 1);
        assert!(app.is_playlist_pin_pending("pl-0"));
        let queued = app.deferred_spawns.len();
        app.toggle_playlist_pin("pl-4");
        app.move_playlist("pl-1", -1);
        assert_eq!(app.deferred_spawns.len(), queued);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("still being saved"))
        );
        app.deferred_spawns.remove(0)(&mut app);
        assert!(!app.is_playlist_pin_pending("pl-0"));
        assert!(!app.pinned_playlists.contains(&"pl-4".into()));
    }

    #[test]
    fn offline_and_stale_account_pin_writes_never_fake_or_leak_state() {
        let mut app = app();
        app.toggle_playlist_pin("pl-0");
        let pinned_before = app.pinned_playlists.clone();
        app.offline_mode = true;
        app.toggle_playlist_pin("pl-1");
        app.move_playlist("pl-0", 1);
        assert_eq!(app.pinned_playlists, pinned_before);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Offline Mode"))
        );

        app.offline_mode = false;
        app.defer_spawns = true;
        app.toggle_playlist_pin("pl-1");
        let stale = app.deferred_spawns.remove(0);
        app.sign_out();
        assert!(app.playlist_pin_pending.is_none());
        assert!(app.pinned_playlists.is_empty() || app.pinned_playlists == ["pl-0"]);
        app.deferred_spawns.remove(0)(&mut app);
        let pins_before = app.pinned_playlists.clone();
        let toast_before = app.toast.clone();
        stale(&mut app);
        assert_eq!(app.pinned_playlists, pins_before);
        assert_eq!(app.toast, toast_before);
        assert!(app.playlist_pin_pending.is_none());
    }

    #[test]
    fn song_pins_resolve_library_ids_toggle_with_refresh_and_roll_back() {
        let mut app = app();
        let catalog_track = Track {
            id: "101".into(),
            title: "Catalog Song".into(),
            ..Track::default()
        };
        let library_track = Track {
            id: "101".into(),
            cloud_id: Some("i.lib101".into()),
            title: "Library Song".into(),
            ..Track::default()
        };
        assert_eq!(app.song_pin_id(&library_track).as_deref(), Some("i.lib101"));
        // Without cloud_id, a loaded library song resolves the library ID.
        assert_eq!(app.song_pin_id(&catalog_track), None);
        app.lib_songs = Load::Ready(vec![library_track.clone()]);
        assert_eq!(app.song_pin_id(&catalog_track).as_deref(), Some("i.lib101"));
        assert!(app.song_pin_available(&catalog_track));
        assert!(app.can_toggle_song_pin(&catalog_track));
        assert!(!app.is_song_pinned(&library_track));

        app.toggle_song_pin(&catalog_track);
        assert!(app.is_song_pinned(&library_track));
        assert_eq!(
            app.be.catalog.library_pins().unwrap(),
            vec![LibraryPin::new(
                "i.lib101",
                LibraryPinKind::Song,
                Some("pin-pos-0001".into())
            )]
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Song pinned"))
        );

        app.toggle_song_pin(&library_track);
        assert!(!app.is_song_pinned(&library_track));
        assert!(app.be.catalog.library_pins().unwrap().is_empty());

        // Unconfirmed 202 and write failure roll back and expose errors.
        let unconfirmed = track(lyra_core::mock::FAIL_SONG_PIN_PENDING, "Pending");
        app.toggle_song_pin(&unconfirmed);
        assert!(!app.is_song_pinned(&unconfirmed));
        assert!(!app.is_song_pin_pending(&unconfirmed));
        assert_eq!(app.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error));
        let failed = track(lyra_core::mock::FAIL_SONG_PIN, "Failed");
        app.toggle_song_pin(&failed);
        assert!(!app.is_song_pinned(&failed));
        assert_eq!(app.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error));

        // Catalog songs without a resolved library ID never show or send pin UI.
        let catalog_only = track("999999", "Not in library");
        assert!(!app.song_pin_available(&catalog_only));
        assert!(!app.can_toggle_song_pin(&catalog_only));
        app.toggle_song_pin(&catalog_only);
        assert!(!app.song_pins.contains("999999"));
    }

    #[test]
    fn song_pin_concurrency_offline_and_stale_hydration_are_guarded() {
        let mut app = app();
        let library = Track {
            id: "101".into(),
            cloud_id: Some("i.lib101".into()),
            title: "Library Song".into(),
            ..Track::default()
        };
        app.defer_spawns = true;
        app.toggle_song_pin(&library);
        assert!(app.is_song_pin_pending(&library));
        let queued = app.deferred_spawns.len();
        app.toggle_song_pin(&library);
        assert_eq!(app.deferred_spawns.len(), queued);
        app.deferred_spawns.remove(0)(&mut app);
        assert!(!app.is_song_pin_pending(&library));
        assert!(app.is_song_pinned(&library));

        app.defer_spawns = true;
        app.toggle_song_pin(&library);
        let stale = app.deferred_spawns.remove(0);
        app.sign_out();
        assert!(app.song_pins.is_empty());
        assert!(app.song_pin_pending.is_empty());
        app.deferred_spawns.remove(0)(&mut app);
        let pins = app.song_pins.clone();
        let toast = app.toast.clone();
        stale(&mut app);
        assert_eq!(app.song_pins, pins);
        assert_eq!(app.toast, toast);
        assert!(!app.is_song_pin_pending(&library));

        let mut app = self::app();
        app.offline_mode = true;
        assert!(!app.can_toggle_song_pin(&library));
        app.toggle_song_pin(&library);
        assert!(app.song_pins.is_empty());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Offline Mode"))
        );
    }

    #[test]
    fn stale_or_failed_pin_hydration_keeps_existing_state() {
        let mut app = app();
        app.pinned_playlists = vec!["pl-0".into()];
        app.song_pins.insert("i.keep".into());
        let seq = app.pin_hydrate_seq;
        assert!(!app.finish_library_pin_hydration(
            app.catalog_gen,
            seq.wrapping_sub(1),
            Ok(vec![LibraryPin::new(
                "pl-1",
                LibraryPinKind::Playlist,
                Some("X".into())
            )])
        ));
        assert_eq!(app.pinned_playlists, ["pl-0"]);
        assert!(app.song_pins.contains("i.keep"));

        app.pin_hydrate_seq = seq.wrapping_add(7);
        assert!(!app.finish_library_pin_hydration(
            app.catalog_gen,
            seq.wrapping_add(7),
            Err(Error::Network("offline".into()))
        ));
        assert_eq!(app.pinned_playlists, ["pl-0"]);
        assert!(app.song_pins.contains("i.keep"));
    }
}
