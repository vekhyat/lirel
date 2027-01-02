//! Account library pins: ordered playlists and library songs on Apple's servers.
//!
//! Writes answer 202 Accepted and apply asynchronously. Every mutation keeps its pending state
//! while refreshing the full pins list with bounded backoff until a fresh snapshot confirms it;
//! otherwise the optimistic sidebar/menu state is rolled back and the failure is exposed. The
//! accepted write itself is never replayed. Local playlist ordering, Smart Playlists and
//! download pins stay on this computer.

use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::Duration;

use lyra_core::{Error, LibraryPin, LibraryPinKind, Track};

use super::account::AccountEpoch;
use super::{Load, Lyra};
use crate::backend::Backend;

/// Number of full pin-list reads used to confirm an accepted asynchronous write.
const PIN_CONFIRM_ATTEMPTS: usize = 6;

fn pin_confirm_delay(attempt: usize) -> Duration {
    if cfg!(test) {
        return Duration::ZERO;
    }
    match attempt {
        1 => Duration::from_millis(120),
        2 => Duration::from_millis(260),
        3 => Duration::from_millis(520),
        4 => Duration::from_millis(1_000),
        _ => Duration::from_millis(1_800),
    }
}

/// Refreshes pins after an accepted write until `confirm` sees the server state or the bounded
/// retry window expires. It never repeats the mutation itself.
fn confirm_pin_write(
    be: &Backend,
    epoch: &AccountEpoch,
    mut confirm: impl FnMut(&[LibraryPin]) -> bool,
) -> lyra_core::Result<Vec<LibraryPin>> {
    for attempt in 0..PIN_CONFIRM_ATTEMPTS {
        if attempt > 0 {
            let delay = pin_confirm_delay(attempt);
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
        if !epoch.current() {
            return Err(Error::Unauthorized);
        }
        match epoch.request(|| be.catalog.library_pins()) {
            Ok(pins) if confirm(&pins) => return Ok(pins),
            Ok(_) => {}
            Err(err) if matches!(err, Error::Unauthorized | Error::SessionExpired) => {
                return Err(err);
            }
            Err(_) => {}
        }
    }
    Err(Error::NotConfirmed)
}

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

    fn library_pin_hydration_current(&self) -> bool {
        self.pin_hydration == Some(self.library_hydration_key())
    }

    fn invalidate_library_pin_hydration(&mut self) {
        self.pin_hydration = None;
        self.pin_hydrate_seq = self.pin_hydrate_seq.wrapping_add(1);
    }

    /// Reads the complete paged account pin list, keeping existing state on failure.
    pub fn hydrate_library_pins(&mut self) {
        if !self.uses_server_pins() || !self.can_spawn() {
            return;
        }
        // A current-key load or in-flight load already covers this catalog/account epoch.
        // Mutations, refresh and account switches clear or advance the key above.
        if !self.startup.force_refresh && self.library_pin_hydration_current() {
            return;
        }
        self.pin_hydrate_seq = self.pin_hydrate_seq.wrapping_add(1);
        let seq = self.pin_hydrate_seq;
        let epoch = self.catalog_gen;
        self.pin_hydration = Some(self.library_hydration_key());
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
        if self
            .pin_hydration
            .is_some_and(|key| key != self.library_hydration_key())
        {
            self.pin_hydration = None;
            return false;
        }
        match result {
            Ok(pins) => {
                self.pin_hydration = Some(self.library_hydration_key());
                self.apply_library_pins(pins)
            }
            Err(err) => {
                log::debug!("library pins hydration unavailable: {err}");
                self.pin_hydration = None;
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
        C: FnMut(&[LibraryPin]) -> bool + Send + 'static,
    {
        self.spawn_account_change(
            "pin playlist",
            tr!("toast.playlist_pin_failed"),
            move |be, epoch| {
                epoch.request(move || write(be))?;
                confirm_pin_write(be, epoch, confirm)
            },
            move |s, pins| s.finish_playlist_pin_success(token, pins),
            move |s, _| s.finish_playlist_pin_failure(token),
        );
    }

    fn playlist_needs_catalog_link(&self, id: &str) -> bool {
        if self.catalog_linked_playlists.contains(id) {
            return false;
        }
        let metadata = self
            .playlists
            .get(id)
            .and_then(Load::ready)
            .or_else(|| {
                self.lib_playlists
                    .ready()
                    .and_then(|list| list.iter().find(|playlist| playlist.id == id))
            })
            .or_else(|| {
                self.session_playlists
                    .iter()
                    .find(|playlist| playlist.id == id)
            });
        match metadata {
            Some(playlist) => {
                playlist.is_library
                    && !playlist.is_favorite_songs()
                    && playlist.has_catalog == Some(false)
            }
            // The playlist metadata may not have landed yet (for example immediately after
            // creation); conservatively link before the explicit pin write.
            None => true,
        }
    }

    fn mark_playlist_catalog_linked(&mut self, id: &str) {
        self.catalog_linked_playlists.insert(id.to_string());
        let mark = |playlist: &mut lyra_core::Playlist| {
            if playlist.id == id {
                playlist.has_catalog = Some(true);
            }
        };
        for load in self.playlists.values_mut() {
            if let Load::Ready(playlist) = load {
                mark(playlist);
            }
        }
        if let Load::Ready(list) = &mut self.lib_playlists {
            for playlist in list {
                mark(playlist);
            }
        }
        for playlist in &mut self.session_playlists {
            mark(playlist);
        }
    }

    pub(super) fn toggle_server_playlist_pin(&mut self, id: &str) {
        if !self.uses_server_pins() || !self.can_spawn() {
            return;
        }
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
        let link_catalog = pinned && self.playlist_needs_catalog_link(id);
        self.spawn_playlist_pin_write(
            token,
            move |be| {
                if link_catalog {
                    be.catalog.link_library_playlist_catalog(&target)?;
                }
                be.catalog.set_playlist_pinned(&target, pinned)
            },
            move |pins| {
                let present = pins
                    .iter()
                    .any(|pin| pin.kind == LibraryPinKind::Playlist && pin.id == confirm_id);
                present == pinned
            },
        );
    }

    pub(super) fn move_server_playlist_pin(&mut self, id: &str, delta: i32) {
        if !self.uses_server_pins() || !self.can_spawn() {
            return;
        }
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
        if pending.action == PlaylistPinAction::Pin {
            self.mark_playlist_catalog_linked(&pending.id);
        }
        self.apply_library_pins(pins);
        self.invalidate_library_pin_hydration();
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
        self.invalidate_library_pin_hydration();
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
        self.uses_server_pins() && self.song_pin_id(track).is_some()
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
        self.song_pin_available(track) && !self.is_song_pin_pending(track)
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
        if !self.uses_server_pins() {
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
                confirm_pin_write(be, epoch, move |pins| {
                    has_song_pin(pins, &confirm_id) == desired
                })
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
        self.invalidate_library_pin_hydration();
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
        self.invalidate_library_pin_hydration();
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
            self.invalidate_library_pin_hydration();
            self.bump_pin_revision();
        }
    }

    /// Clears account-bound pin writes and optimistic state when the account changes.
    ///
    /// Server-backed playlist pins, their order and position UUIDs are account state and are
    /// dropped immediately; catalogs without server pins keep their local-only pins. Download
    /// collections and local playlist ordering live elsewhere and are preserved.
    pub(super) fn reset_pin_state_for_account(&mut self) {
        let server_backed = self.be.catalog.supports_library_pins();
        let cleared_pins = server_backed && !self.pinned_playlists.is_empty();
        if server_backed {
            self.pinned_playlists.clear();
        }
        let had_server_state = cleared_pins
            || !self.playlist_pin_positions.is_empty()
            || self.playlist_pin_pending.is_some()
            || !self.song_pins.is_empty()
            || !self.song_pin_pending.is_empty();
        self.playlist_pin_pending = None;
        self.playlist_pin_positions.clear();
        self.playlist_pin_seq = self.playlist_pin_seq.wrapping_add(1);
        self.song_pins.clear();
        self.song_pin_pending.clear();
        self.song_pin_seq = self.song_pin_seq.wrapping_add(1);
        self.pin_hydrate_seq = self.pin_hydrate_seq.wrapping_add(1);
        self.pin_hydration = None;
        self.catalog_linked_playlists.clear();
        self.playlist_order_cache.get_mut().clear();
        if had_server_state {
            self.save_soon();
        }
        self.bump_pin_revision();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Saved, ToastKind};
    use crate::backend::Backend;
    use lyra_core::Catalog;

    fn app() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app
    }

    fn app_with_mock() -> (Lyra, std::sync::Arc<lyra_core::mock::MockCatalog>) {
        let mock = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        let mut be = Backend::mock();
        be.catalog = mock.clone();
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.boot();
        (app, mock)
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
        app.startup.force_refresh = true;
        app.hydrate_library_pins();
        app.startup.force_refresh = false;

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
    fn hydration_guards_skip_repeats_and_invalidate_on_mutation_refresh_and_account_change() {
        let (mut app, mock) = app_with_mock();
        // Headless mock boot already hydrates the account's pins once.
        let booted = mock.library_pin_reads();
        assert!(booted >= 1, "boot hydrates the mock account's pins");
        app.hydrate_library_pins();
        assert_eq!(
            mock.library_pin_reads(),
            booted,
            "a boot-loaded pin list is not walked again"
        );

        // Loading guard: a forced request does not restart while its completion is queued.
        app.defer_spawns = true;
        app.startup.force_refresh = true;
        app.hydrate_library_pins();
        app.startup.force_refresh = false;
        let reads = mock.library_pin_reads();
        assert_eq!(
            reads,
            booted + 1,
            "a forced refresh reads the pin list once"
        );
        app.hydrate_library_pins();
        assert_eq!(
            mock.library_pin_reads(),
            reads,
            "a loading pin walk must not be restarted"
        );
        app.deferred_spawns.remove(0)(&mut app);
        app.defer_spawns = false;
        app.hydrate_library_pins();
        assert_eq!(
            mock.library_pin_reads(),
            reads,
            "the completed pin load stays guarded"
        );

        // A pin mutation invalidates the guard even though its confirmation refreshed pins.
        let reads = mock.library_pin_reads();
        app.toggle_playlist_pin("pl-1");
        assert!(
            app.is_playlist_pinned("pl-1"),
            "mutation updates pin presentation immediately"
        );
        let after_mutation = mock.library_pin_reads();
        assert_eq!(after_mutation, reads + 1);
        app.hydrate_library_pins();
        assert_eq!(
            mock.library_pin_reads(),
            after_mutation + 1,
            "mutation invalidates pin hydration"
        );
        assert!(
            app.is_playlist_pinned("pl-1"),
            "refreshed hydration keeps mutated pin presentation"
        );
        let loaded = mock.library_pin_reads();
        app.hydrate_library_pins();
        assert_eq!(mock.library_pin_reads(), loaded);

        // A manual refresh invalidates pins hydration and starts one new read.
        let reads = mock.library_pin_reads();
        app.refresh();
        assert_eq!(
            mock.library_pin_reads(),
            reads + 1,
            "refresh invalidates pin hydration"
        );

        // Account switch clears the guard; the new session hydrates once and then skips.
        app.sign_out();
        let reads = mock.library_pin_reads();
        app.reload_for_account();
        assert_eq!(
            mock.library_pin_reads(),
            reads + 1,
            "account switch hydrates pins for the new session"
        );
        let reads = mock.library_pin_reads();
        app.hydrate_library_pins();
        assert_eq!(
            mock.library_pin_reads(),
            reads,
            "the new session's pins stay guarded"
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

        // Accepted 202 that a fresh pins read does not show keeps retrying briefly, then
        // rolls back and exposes failure.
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
    fn expired_session_server_pin_routes_never_fall_back_to_local_persistence() {
        let (mut app, mock) = app_with_mock();
        app.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.settings.creds = lyra_core::Credentials {
            developer_token: "developer".into(),
            media_user_token: "media".into(),
            storefront: "us".into(),
        };
        app.lib_playlists = Load::Ready(mock.library_playlists().unwrap());
        app.toggle_playlist_pin("pl-1");
        assert_eq!(app.pinned_playlists, ["pl-1"]);
        assert!(app.expire_session());
        app.be.mock = false;
        assert!(!app.settings.creds.signed_in());
        assert!(
            app.lib_playlists.ready().is_some(),
            "cached playlists stay visible after expiry"
        );

        let writes = mock.playlist_pin_writes();
        let moves = mock.playlist_pin_moves();
        let pins_before = app.pinned_playlists.clone();
        let toast_before = app.toast.clone();
        app.toggle_playlist_pin("pl-0");
        assert_eq!(app.pinned_playlists, pins_before);
        assert_eq!(mock.playlist_pin_writes(), writes);
        assert_eq!(
            app.toast, toast_before,
            "no local pin feedback or server write"
        );

        // A pinned move route is gated as well even if cached pin state is still present.
        app.pinned_playlists = vec!["pl-1".into(), "pl-2".into()];
        app.move_playlist("pl-2", -1);
        assert_eq!(app.pinned_playlists, ["pl-1", "pl-2"]);
        assert_eq!(mock.playlist_pin_moves(), moves);
        app.toggle_server_playlist_pin("pl-0");
        app.move_server_playlist_pin("pl-1", 1);
        assert_eq!(app.pinned_playlists, ["pl-1", "pl-2"]);
        assert_eq!(mock.playlist_pin_writes(), writes);
        assert_eq!(mock.playlist_pin_moves(), moves);

        // Local-only unpinned ordering remains local and local-only catalogs keep local pins.
        app.pinned_playlists.clear();
        app.playlist_order = vec!["pl-4".into(), "pl-3".into(), "pl-2".into()];
        app.move_playlist("pl-4", 1);
        assert_eq!(
            app.playlist_order,
            ["pl-3", "pl-4", "pl-2", "pl-0", "pl-1", "pl-fav"]
        );
        assert_eq!(mock.playlist_pin_moves(), moves);

        let local = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        local.set_library_pins_supported(false);
        let mut be = Backend::mock();
        be.catalog = local;
        be.mock = false;
        let mut local_app = Lyra::new(be, Saved::default());
        local_app.sync = true;
        local_app.lib_playlists = Load::Ready(
            [("a", "Alpha"), ("b", "Beta")]
                .map(|(id, title)| lyra_core::Playlist {
                    id: id.into(),
                    title: title.into(),
                    is_library: true,
                    ..Default::default()
                })
                .to_vec(),
        );
        local_app.toggle_playlist_pin("a");
        local_app.toggle_playlist_pin("b");
        assert_eq!(local_app.pinned_playlists, ["a", "b"]);
        local_app.move_playlist("b", -1);
        assert_eq!(local_app.pinned_playlists, ["b", "a"]);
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
        assert!(
            app.pinned_playlists.is_empty(),
            "server-backed playlist pins clear promptly on sign-out"
        );
        assert!(app.playlist_pin_positions.is_empty());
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
    fn bounded_202_confirmation_polls_without_rewriting_and_keeps_pending_until_settled() {
        let (mut app, mock) = app_with_mock();
        let made = mock.create_library_playlist("Delayed", None, &[]).unwrap();
        app.lib_playlists = Load::Ready(mock.library_playlists().unwrap());
        // The first full pins read after the accepted write is still stale; the second
        // contains the applied pin.
        mock.set_pin_confirmation_delay(1);
        let reads = mock.library_pin_reads();
        let writes = mock.playlist_pin_writes();
        app.defer_spawns = true;
        app.toggle_playlist_pin(&made.id);
        // The worker completed its bounded confirmation, but the UI callback is still queued,
        // so the write remains pending and concurrent pin actions are refused.
        assert!(app.is_playlist_pin_pending(&made.id));
        assert_eq!(mock.playlist_pin_writes(), writes + 1);
        assert_eq!(mock.library_pin_reads(), reads + 2);
        assert_eq!(app.deferred_spawns.len(), 1);
        let queued = app.deferred_spawns.len();
        app.toggle_playlist_pin("pl-1");
        assert_eq!(app.deferred_spawns.len(), queued);
        app.deferred_spawns.remove(0)(&mut app);
        app.defer_spawns = false;
        assert!(!app.is_playlist_pin_pending(&made.id));
        assert!(app.is_playlist_pinned(&made.id));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.kind == ToastKind::Success)
        );
        assert_eq!(mock.playlist_pin_writes(), writes + 1);

        // A 202 that never becomes visible exhausts the bounded confirmation reads, shows the
        // not-confirmed timeout, rolls back, and still does not rewrite the pin.
        let pending = mock
            .create_library_playlist(lyra_core::mock::FAIL_PLAYLIST_PIN_PENDING, None, &[])
            .unwrap();
        app.lib_playlists = Load::Ready(mock.library_playlists().unwrap());
        let reads = mock.library_pin_reads();
        let writes = mock.playlist_pin_writes();
        app.toggle_playlist_pin(&pending.id);
        assert_eq!(
            mock.library_pin_reads() - reads,
            PIN_CONFIRM_ATTEMPTS,
            "confirmation polling must be bounded"
        );
        assert_eq!(
            mock.playlist_pin_writes(),
            writes + 1,
            "timeout must not replay the write"
        );
        assert!(!app.is_playlist_pin_pending(&pending.id));
        assert!(!app.is_playlist_pinned(&pending.id));
        let toast = app.toast.as_ref().expect("timeout toast");
        assert_eq!(toast.kind, ToastKind::Error);
        assert!(toast.text.contains("confirmed this change"));

        // Song pins use the same bounded confirmation and never repeat the write.
        let song = track("i.delayed", "Delayed Song");
        mock.set_pin_confirmation_delay(2);
        let reads = mock.library_pin_reads();
        let writes = mock.song_pin_writes();
        app.toggle_song_pin(&song);
        assert_eq!(mock.song_pin_writes(), writes + 1);
        assert_eq!(mock.library_pin_reads(), reads + 3);
        assert!(app.is_song_pinned(&song));
        assert!(!app.is_song_pin_pending(&song));
    }

    #[test]
    fn newly_created_playlist_links_catalog_before_pinning_and_link_failure_blocks_pin() {
        let (mut app, mock) = app_with_mock();
        let made = mock.create_library_playlist("New Mix", None, &[]).unwrap();
        assert_eq!(made.has_catalog, Some(false));
        app.lib_playlists = Load::Ready(mock.library_playlists().unwrap());
        app.playlists
            .insert(made.id.clone(), Load::Ready(made.clone()));
        let links = mock.catalog_link_calls();
        let writes = mock.playlist_pin_writes();
        app.toggle_playlist_pin(&made.id);
        assert_eq!(mock.catalog_link_calls(), links + 1);
        assert_eq!(mock.playlist_pin_writes(), writes + 1);
        assert!(app.is_playlist_pinned(&made.id));
        assert_eq!(
            app.lib_playlists
                .ready()
                .unwrap()
                .iter()
                .find(|playlist| playlist.id == made.id)
                .and_then(|playlist| playlist.has_catalog),
            Some(true)
        );
        // Once linked, toggling again never repeats the catalog link write.
        app.toggle_playlist_pin(&made.id);
        app.toggle_playlist_pin(&made.id);
        assert_eq!(mock.catalog_link_calls(), links + 1);

        // A failed catalog link aborts pinning before the pin write and rolls back.
        let failing = mock
            .create_library_playlist(lyra_core::mock::FAIL_PLAYLIST_LINK, None, &[])
            .unwrap();
        app.lib_playlists = Load::Ready(mock.library_playlists().unwrap());
        let writes = mock.playlist_pin_writes();
        app.toggle_playlist_pin(&failing.id);
        assert_eq!(mock.catalog_link_calls(), links + 2);
        assert_eq!(
            mock.playlist_pin_writes(),
            writes,
            "pin must not be written when the required catalog link fails"
        );
        assert!(!app.is_playlist_pinned(&failing.id));
        assert!(!app.is_playlist_pin_pending(&failing.id));
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.kind),
            Some(ToastKind::Error)
        );
    }

    #[test]
    fn server_backed_pins_clear_on_startup_reset_and_signout_but_local_only_pins_survive() {
        // A saved server pin must not leak into startup, even when hydration later fails.
        let saved = Saved {
            pinned_playlists: vec!["pl-0".into()],
            playlist_order: vec!["pl-4".into(), "pl-2".into()],
            ..Saved::default()
        };
        let mock = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        let mut be = Backend::mock();
        be.catalog = mock;
        let mut app = Lyra::new(be, saved.clone());
        app.sync = true;
        assert!(app.pinned_playlists.is_empty());
        assert!(app.saved.pinned_playlists.is_empty());
        assert_eq!(
            app.playlist_order,
            ["pl-4", "pl-2"],
            "local unpinned playlist ordering is not account pin state"
        );
        let seq = app.pin_hydrate_seq;
        assert!(!app.finish_library_pin_hydration(
            app.catalog_gen,
            seq,
            Err(Error::Network("offline".into()))
        ));
        assert!(app.pinned_playlists.is_empty());

        // Switching/signing out clears server pins, their positions, and pending optimistic
        // restores promptly, while preserving local order and download collections.
        let (mut app, _) = app_with_mock();
        app.playlist_order = vec!["pl-4".into(), "pl-2".into()];
        app.toggle_playlist_pin("pl-0");
        app.toggle_playlist_pin("pl-1");
        assert_eq!(app.pinned_playlists, ["pl-0", "pl-1"]);
        assert!(!app.playlist_pin_positions.is_empty());
        app.defer_spawns = true;
        app.toggle_playlist_pin("pl-2");
        assert!(app.playlist_pin_pending.is_some());
        app.sign_out();
        assert!(app.pinned_playlists.is_empty());
        assert!(app.playlist_pin_positions.is_empty());
        assert!(app.playlist_pin_pending.is_none());
        assert!(app.song_pins.is_empty());
        assert_eq!(app.playlist_order, ["pl-4", "pl-2"]);
        app.deferred_spawns.remove(0)(&mut app);
        assert!(app.pinned_playlists.is_empty());
        assert!(app.playlist_pin_positions.is_empty());
        assert!(app.playlist_pin_pending.is_none());

        // Catalogs without server pins keep their local-only pins across reset.
        let mock = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        mock.set_library_pins_supported(false);
        let mut be = Backend::mock();
        be.catalog = mock;
        let local = Saved {
            pinned_playlists: vec!["pl-0".into()],
            ..Saved::default()
        };
        let mut app = Lyra::new(be, local);
        app.sync = true;
        assert_eq!(app.pinned_playlists, ["pl-0"]);
        app.reset_pin_state_for_account();
        assert_eq!(app.pinned_playlists, ["pl-0"]);
    }

    #[test]
    fn song_pins_require_signed_in_server_catalog_for_availability_and_toggle() {
        let (mut app, mock) = app_with_mock();
        app.be.mock = false;
        app.settings.creds = lyra_core::Credentials::default();
        let library = Track {
            id: "101".into(),
            cloud_id: Some("i.signed".into()),
            title: "Library Song".into(),
            ..Track::default()
        };
        assert!(!app.song_pin_available(&library));
        assert!(!app.can_toggle_song_pin(&library));
        let writes = mock.song_pin_writes();
        app.toggle_song_pin(&library);
        assert_eq!(mock.song_pin_writes(), writes);
        assert!(app.song_pins.is_empty());

        app.settings.creds = lyra_core::Credentials {
            developer_token: "developer".into(),
            media_user_token: "media".into(),
            storefront: "us".into(),
        };
        assert!(app.song_pin_available(&library));
        assert!(app.can_toggle_song_pin(&library));
        app.toggle_song_pin(&library);
        assert_eq!(mock.song_pin_writes(), writes + 1);
        assert!(app.is_song_pinned(&library));

        // Offline availability is hidden too, and toggling still explains Offline Mode.
        app.offline_mode = true;
        assert!(!app.song_pin_available(&library));
        assert!(!app.can_toggle_song_pin(&library));
        app.toggle_song_pin(&library);
        assert_eq!(mock.song_pin_writes(), writes + 1);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("Offline Mode"))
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
