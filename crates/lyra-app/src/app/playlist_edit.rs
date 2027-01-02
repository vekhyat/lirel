//! Creating, appending, rewriting, and deleting library playlists.
//!
//! Every write to an existing library playlist carries the account epoch, uses a per-playlist
//! in-flight token, and checks that fresh server occurrences still match the displayed
//! snapshot before replacing the complete list. The epoch is checked again immediately before
//! the single replacement PUT, and rejections reload server truth where possible.

use std::collections::HashSet;

use lyra_core::{Playlist, PlaylistTrackRef, Track};
use rune::TextEdit;

use super::{
    AccountUi, Load, Lyra, Page, PlaylistWrite, playlist_save, playlists::is_favorite_songs,
};
use crate::ui::add_playlist::AddPlaylistMenu;
use crate::ui::new_playlist::NewPlaylistEditor;

const PENDING_PREFIX: &str = "pending-playlist-";
const CREATE_FAILED: rune_i18n::Key = msg!("playlist.create_failed");
/// Apple Music accepts at most 100 playlist track items per request.
const PLAYLIST_TRACK_BATCH: usize = 100;

fn ensure_epoch_current(epoch: &super::account::AccountEpoch) -> lyra_core::Result<()> {
    if epoch.current() {
        Ok(())
    } else {
        Err(lyra_core::Error::Unauthorized)
    }
}

/// Explicit confirmation for deleting an editable Apple playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletePlaylistPrompt {
    pub id: String,
    pub title: String,
    pub track_count: Option<usize>,
}

impl Lyra {
    pub fn is_playlist_write_pending(&self, id: &str) -> bool {
        self.playlist_write_pending.contains_key(id)
    }

    /// Library playlist mutations require a settled signed-in session on real catalogs.
    /// Mock catalogs keep working without credentials for demos and tests.
    pub(super) fn can_mutate_library_playlists(&self) -> bool {
        self.be.mock
            || (self.settings.creds.signed_in()
                && matches!(self.settings.account, AccountUi::SignedIn { .. }))
    }

    fn playlist_metadata(&self, id: &str) -> Option<&Playlist> {
        if let Some(Load::Ready(playlist)) = self.playlists.get(id) {
            return Some(playlist);
        }
        self.lib_playlists
            .ready()
            .and_then(|list| list.iter().find(|playlist| playlist.id == id))
    }

    /// Whether this is an Apple library playlist that permits edits.
    pub fn can_edit_playlist(&self, id: &str) -> bool {
        let id = id.trim();
        self.can_mutate_library_playlists()
            && !id.is_empty()
            && !id.starts_with(PENDING_PREFIX)
            && self.playlist_metadata(id).is_some_and(|playlist| {
                playlist.is_library && playlist.can_edit && !is_favorite_songs(playlist)
            })
    }

    /// Whether the playlist may be removed. Favourite Songs and read-only mixes are protected.
    pub fn can_delete_playlist(&self, id: &str) -> bool {
        self.can_edit_playlist(id) && !self.offline_mode && !self.is_playlist_write_pending(id)
    }

    /// Whether a song occurrence can be removed from the currently displayed playlist page.
    pub fn can_remove_playlist_track(&self, id: &str) -> bool {
        self.can_edit_playlist(id)
            && !self.offline_mode
            && !self.is_playlist_write_pending(id)
            && !self.is_playlist_view_transformed()
    }

    pub(super) fn begin_playlist_write(&mut self, id: &str) -> Option<u64> {
        if id.is_empty()
            || self.is_playlist_write_pending(id)
            || !self.can_mutate_library_playlists()
        {
            return None;
        }
        self.playlist_write_seq = self.playlist_write_seq.wrapping_add(1);
        let token = self.playlist_write_seq;
        // A fetch can finish after this write's pending token has already been removed.
        if let Some(load) = self.playlist_loads.get_mut(id) {
            load.invalidated_by_write = true;
        }
        self.playlist_write_pending.insert(
            id.to_string(),
            PlaylistWrite {
                token,
                reload_after: false,
            },
        );
        Some(token)
    }

    /// Ends only the matching in-flight write, so a stale callback cannot clear a newer one.
    /// Returns whether an authoritative reload was deferred while this write ran.
    pub(super) fn end_playlist_write(&mut self, id: &str, token: u64) -> Option<bool> {
        let reload_after = {
            let write = self.playlist_write_pending.get(id)?;
            if write.token != token {
                return None;
            }
            write.reload_after
        };
        self.playlist_write_pending.remove(id);
        Some(reload_after)
    }

    pub(super) fn playlist_write_is_current(&self, id: &str, token: u64) -> bool {
        self.playlist_write_pending
            .get(id)
            .is_some_and(|write| write.token == token)
    }

    /// Keeps a requested playlist reload deferred until the in-flight write completes.
    pub(super) fn defer_playlist_reload_if_writing(&mut self, id: &str) -> bool {
        if let Some(write) = self.playlist_write_pending.get_mut(id) {
            write.reload_after = true;
            true
        } else {
            false
        }
    }

    fn sync_visible_playlist_tracks(&mut self, id: &str, tracks: Vec<Track>) {
        if let Some(Load::Ready(playlist)) = self.playlists.get_mut(id) {
            playlist.tracks = tracks.clone();
        }
        if let Load::Ready(list) = &mut self.lib_playlists
            && let Some(playlist) = list.iter_mut().find(|playlist| playlist.id == id)
        {
            playlist.tracks = tracks.clone();
        }
        if let Some(playlist) = self
            .session_playlists
            .iter_mut()
            .find(|playlist| playlist.id == id)
        {
            playlist.tracks = tracks;
        }
        self.lib_view_cache.get_mut().clear();
    }

    fn clear_local_playlist_order(&mut self, id: &str) {
        if self.track_order.remove(id).is_some() {
            self.save_soon();
        }
        self.lib_view_cache.get_mut().clear();
    }

    pub(super) fn show_playlist_busy(&mut self) {
        self.show_info_toast(tr!("playlist.busy"));
    }

    /// Reloads an open playlist from the server now that no write holds its token.
    pub(super) fn reload_playlist_from_server(&mut self, id: &str) {
        if self.offline_mode || self.is_playlist_write_pending(id) {
            return;
        }
        self.playlists.remove(id);
        self.load_playlist(id);
    }

    /// Rolls back or reloads the displayed playlist after a failed rewrite. Returns whether
    /// recovery already reloaded or removed the playlist, so a deferred refresh need not repeat.
    fn recover_playlist_rewrite(
        &mut self,
        id: &str,
        before: Vec<Track>,
        err: &lyra_core::Error,
    ) -> bool {
        self.clear_local_playlist_order(id);
        if matches!(err, lyra_core::Error::NotFound) {
            self.prune_deleted_playlist(id);
            return true;
        }
        let needs_reload = matches!(
            err,
            lyra_core::Error::Conflict | lyra_core::Error::Incomplete | lyra_core::Error::ReadOnly
        );
        if needs_reload && !self.offline_mode {
            self.playlists.remove(id);
            self.sync_visible_playlist_tracks(id, before);
            self.load_playlist(id);
            if matches!(err, lyra_core::Error::ReadOnly) {
                self.lib_playlists = Load::Idle;
                self.load_library_playlists();
            }
            true
        } else {
            self.sync_visible_playlist_tracks(id, before);
            false
        }
    }

    fn rewrite_playlist_tracks(
        &mut self,
        id: &str,
        before: Vec<Track>,
        after: Vec<Track>,
        success: String,
        failed: &'static str,
    ) {
        if !self.can_mutate_library_playlists() {
            return;
        }
        let Some(expected) = PlaylistTrackRef::from_tracks(&before) else {
            self.report_failure(tr!("playlist.edit_failed"), &lyra_core::Error::Incomplete);
            return;
        };
        let Some(desired) = PlaylistTrackRef::from_tracks(&after) else {
            self.report_failure(tr!("playlist.edit_failed"), &lyra_core::Error::Incomplete);
            return;
        };
        let Some(token) = self.begin_playlist_write(id) else {
            self.show_playlist_busy();
            return;
        };
        self.clear_local_playlist_order(id);
        self.sync_visible_playlist_tracks(id, after.clone());

        let target = id.to_string();
        let id_done = id.to_string();
        let id_undo = id.to_string();
        let success_done = success;
        self.spawn_account_change(
            "edit playlist",
            failed,
            move |be, epoch| {
                let guard = || ensure_epoch_current(epoch);
                epoch.request(|| {
                    be.catalog
                        .edit_library_playlist_tracks_guarded(&target, &expected, &desired, &guard)
                })
            },
            move |s, ()| {
                let Some(reload_after) = s.end_playlist_write(&id_done, token) else {
                    return;
                };
                s.sync_visible_playlist_tracks(&id_done, after.clone());
                s.show_toast(success_done);
                if reload_after {
                    s.reload_playlist_from_server(&id_done);
                }
            },
            move |s, err| {
                let Some(reload_after) = s.end_playlist_write(&id_undo, token) else {
                    return;
                };
                let epoch = s.settings.epoch();
                s.note_session_error(err);
                let keep_reload = reload_after && epoch.current();
                let reloaded = s.recover_playlist_rewrite(&id_undo, before, err);
                if keep_reload && !reloaded {
                    s.reload_playlist_from_server(&id_undo);
                }
            },
        );
    }

    /// Moves a displayed playlist track on Apple's servers after a fresh snapshot check.
    pub fn move_playlist_track(&mut self, id: &str, from: usize, to: usize) {
        let id = id.trim();
        if !self.can_reorder(id) {
            if self.is_playlist_write_pending(id) {
                self.show_playlist_busy();
            } else if self.offline_mode && self.can_edit_playlist(id) {
                self.show_error_toast(tr!("playlist.offline_edit"));
            }
            return;
        }
        let Some(Load::Ready(playlist)) = self.playlists.get(id) else {
            return;
        };
        if from == to || from >= playlist.tracks.len() || to >= playlist.tracks.len() {
            return;
        }
        let before = playlist.tracks.clone();
        let mut after = before.clone();
        let moved = after.remove(from);
        after.insert(to, moved);
        self.rewrite_playlist_tracks(
            id,
            before,
            after,
            tr!("playlist.order_saved").to_string(),
            tr!("playlist.reorder_failed"),
        );
    }

    /// Removes exactly one displayed occurrence of a track from an editable library playlist.
    pub fn remove_playlist_track(&mut self, id: &str, index: usize) {
        let id = id.trim();
        if self.offline_mode {
            self.show_error_toast(tr!("playlist.offline_edit"));
            return;
        }
        if self.is_playlist_write_pending(id) {
            self.show_playlist_busy();
            return;
        }
        if !self.can_remove_playlist_track(id) {
            return;
        }
        let Some(Load::Ready(playlist)) = self.playlists.get(id) else {
            return;
        };
        let Some(removed) = playlist.tracks.get(index) else {
            return;
        };
        let title = removed.title.clone();
        let before = playlist.tracks.clone();
        let mut after = before.clone();
        after.remove(index);
        let success = if title.trim().is_empty() {
            tr!("playlist.track_removed_generic").to_string()
        } else {
            tr!("playlist.track_removed", title = title).to_string()
        };
        self.rewrite_playlist_tracks(id, before, after, success, tr!("playlist.remove_failed"));
    }

    /// Opens explicit confirmation before deleting an editable Apple playlist.
    pub fn open_delete_playlist(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() || !self.can_delete_playlist(id) || self.is_playlist_write_pending(id) {
            return;
        }
        let Some(title) = self.playlist_metadata(id).map(|p| p.title.clone()) else {
            return;
        };
        let track_count = self
            .playlists
            .get(id)
            .and_then(Load::ready)
            .map(|playlist| playlist.tracks.len());
        self.playlist_menu = None;
        self.delete_playlist_prompt = Some(DeletePlaylistPrompt {
            id: id.to_string(),
            title,
            track_count,
        });
    }

    pub fn cancel_delete_playlist(&mut self) {
        self.delete_playlist_prompt = None;
    }

    /// Carries out the confirmed delete; failures keep the row and expose the error.
    pub fn confirm_delete_playlist(&mut self) {
        let Some(prompt) = self.delete_playlist_prompt.take() else {
            return;
        };
        if self.offline_mode {
            self.delete_playlist_prompt = Some(prompt);
            self.show_error_toast(tr!("playlist.offline_edit"));
            return;
        }
        if !self.can_mutate_library_playlists() {
            return;
        }
        if self.is_playlist_write_pending(&prompt.id) {
            self.show_playlist_busy();
            return;
        }
        if !self.can_edit_playlist(&prompt.id) {
            return;
        }
        let Some(token) = self.begin_playlist_write(&prompt.id) else {
            self.show_playlist_busy();
            return;
        };
        let id = prompt.id.clone();
        let id_done = id.clone();
        let id_undo = prompt.id;
        let title = prompt.title;
        self.spawn_account_change(
            "delete playlist",
            tr!("playlist.delete_failed"),
            move |be, epoch| epoch.request(|| be.catalog.delete_library_playlist(&id)),
            move |s, ()| {
                if s.end_playlist_write(&id_done, token).is_none() {
                    return;
                }
                s.prune_deleted_playlist(&id_done);
                s.show_toast(tr!("playlist.deleted", title = title.clone()));
            },
            move |s, err| {
                let Some(reload_after) = s.end_playlist_write(&id_undo, token) else {
                    return;
                };
                let epoch = s.settings.epoch();
                s.note_session_error(err);
                let keep_reload = reload_after && epoch.current();
                if matches!(err, lyra_core::Error::NotFound) {
                    s.prune_deleted_playlist(&id_undo);
                    return;
                }
                if matches!(err, lyra_core::Error::Conflict | lyra_core::Error::ReadOnly)
                    && !s.offline_mode
                {
                    s.lib_playlists = Load::Idle;
                    s.load_library_playlists();
                }
                if keep_reload {
                    s.reload_playlist_from_server(&id_undo);
                }
            },
        );
    }

    fn prune_deleted_playlist(&mut self, id: &str) {
        self.playlists.remove(id);
        if let Load::Ready(list) = &mut self.lib_playlists {
            list.retain(|playlist| playlist.id != id);
        }
        self.playlist_order_cache.get_mut().clear();
        self.playlist_order.retain(|have| have != id);
        self.forget_playlist_pin(id);
        self.pinned_playlists.retain(|have| have != id);
        self.track_order.remove(id);
        self.session_playlists.retain(|playlist| playlist.id != id);
        self.unfinished_playlists
            .retain(|playlist| playlist.playlist_id() != id);
        if let Load::Ready(recent) = &mut self.recent {
            recent.retain(
                |item| !matches!(item, lyra_core::Item::Playlist(playlist) if playlist.id == id),
            );
        }
        self.startup
            .update::<Vec<lyra_core::Item>>("recent", |snapshot| {
                snapshot.retain(|item| {
                !matches!(item, lyra_core::Item::Playlist(playlist) if playlist.id == id)
            });
            });
        self.lib_view_cache.get_mut().clear();
        self.playlist_menu = None;
        self.row_drag = None;
        self.row_drag_settle = None;
        self.if_same_delete_prompt(id);
        // A list refresh from before the delete must not bring the playlist back.
        self.library_changed();
        self.remove_history_pages(|page| is_playlist_page(page, id));
        self.save_soon();
    }

    fn if_same_delete_prompt(&mut self, id: &str) {
        if self
            .delete_playlist_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.id == id)
        {
            self.delete_playlist_prompt = None;
        }
    }

    /// Opens the new-playlist sheet. `tracks` are attached on Create
    /// (one song, or every song of an album).
    pub fn open_new_playlist(&mut self, tracks: Vec<Track>) {
        self.menu = None;
        self.add_playlist = None;
        self.playlist_menu = None;
        self.fullscreen = false;
        self.new_playlist = Some(NewPlaylistEditor {
            name: TextEdit::new(""),
            description: TextEdit::new(""),
            tracks,
        });
    }

    pub fn cancel_new_playlist(&mut self) {
        self.new_playlist = None;
    }

    /// Puts the playlist in the sidebar immediately, opens it, then replaces
    /// the temporary id with the one the catalog returns. A failed call removes
    /// the row and brings the sheet back with the same name.
    pub fn submit_new_playlist(&mut self) {
        let Some(editor) = self.new_playlist.take() else {
            return;
        };
        if self.offline_mode {
            self.new_playlist = Some(editor);
            self.show_error_toast(tr!("playlist.offline_create"));
            return;
        }
        let name = editor.name.text.trim().to_string();
        if name.is_empty() {
            self.new_playlist = Some(editor);
            return;
        }
        if !self.can_mutate_library_playlists() {
            self.new_playlist = Some(editor);
            self.report_failure(
                tr!("playlist.create_failed"),
                &lyra_core::Error::Unauthorized,
            );
            return;
        }
        let description = Some(editor.description.text.trim())
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        let tracks = editor.tracks;
        let pending = format!("{PENDING_PREFIX}{}", self.playlist_seq);
        self.playlist_seq += 1;
        let optimistic = Playlist {
            id: pending.clone(),
            title: name.clone(),
            description: description.clone(),
            artwork: tracks.iter().find_map(|t| t.artwork.clone()),
            is_library: true,
            in_library: true,
            can_edit: true,
            tracks: tracks.clone(),
            ..Default::default()
        };
        self.playlists
            .insert(pending.clone(), Load::Ready(optimistic.clone()));
        if let Load::Ready(list) = &mut self.lib_playlists {
            list.insert(0, optimistic);
            self.playlist_order_cache.get_mut().clear();
        }
        self.reveal_playlist(&pending);
        self.go(Page::Playlist(pending.clone()));
        let desc_for_call = description.clone();
        let made = pending.clone();
        let title_for_done = name.clone();
        self.spawn_account_change(
            "create playlist",
            crate::i18n::text(CREATE_FAILED),
            move |be, epoch| {
                playlist_save::create(be, epoch, &name, desc_for_call.as_deref(), &tracks)
            },
            move |s, outcome| s.finish_new_playlist(&made, &title_for_done, outcome),
            move |s, _| s.revert_created(&pending),
        );
    }

    pub fn open_add_playlist(&mut self, anchor: String, tracks: Vec<Track>) {
        self.menu = None;
        self.playlist_menu = None;
        self.new_playlist = None;
        self.add_playlist = Some(AddPlaylistMenu { anchor, tracks });
    }

    pub fn close_add_playlist(&mut self) {
        self.add_playlist = None;
    }

    /// Appends `tracks` to library playlist `id` when that playlist can be edited.
    /// The songs show up at the end immediately. A failed call takes them back off.
    pub fn add_tracks_to_playlist(&mut self, id: &str, tracks: Vec<Track>) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        if self.offline_mode {
            self.show_error_toast(tr!("playlist.offline_edit"));
            return;
        }
        if !self.can_mutate_library_playlists() {
            return;
        }
        if self.is_playlist_write_pending(id) {
            self.show_playlist_busy();
            return;
        }
        let tracks: Vec<Track> = tracks
            .into_iter()
            .filter(|track| !track.id.trim().is_empty())
            .collect();
        if tracks.is_empty() {
            return;
        }
        if !self.can_edit_playlist(id) {
            return;
        }
        let Some(token) = self.begin_playlist_write(id) else {
            self.show_playlist_busy();
            return;
        };
        let before = self.append_tracks(id, &tracks);
        let target = id.to_string();
        let id_done = id.to_string();
        let id_undo = id.to_string();
        let tracks_sent = tracks.clone();
        self.spawn_account_change(
            "add to playlist",
            tr!("playlist.add_failed"),
            move |be, epoch| {
                for batch in tracks_sent.chunks(PLAYLIST_TRACK_BATCH) {
                    epoch.request(|| be.catalog.add_playlist_tracks(&target, batch))?;
                }
                Ok(())
            },
            move |s, ()| {
                let Some(reload_after) = s.end_playlist_write(&id_done, token) else {
                    return;
                };
                if let Some(Load::Ready(playlist)) = s.playlists.get(&id_done) {
                    let tracks = playlist.tracks.clone();
                    s.sync_visible_playlist_tracks(&id_done, tracks);
                }
                if reload_after {
                    s.reload_playlist_from_server(&id_done);
                }
            },
            move |s, err| {
                let Some(reload_after) = s.end_playlist_write(&id_undo, token) else {
                    return;
                };
                let epoch = s.settings.epoch();
                s.note_session_error(err);
                // An earlier batch may already be on the server. Reconcile it instead
                // of leaving the optimistic rollback visible and inviting a duplicate retry.
                let keep_reload =
                    (reload_after || tracks.len() > PLAYLIST_TRACK_BATCH) && epoch.current();
                s.revert_added(&id_undo, &tracks, before);
                if keep_reload {
                    s.reload_playlist_from_server(&id_undo);
                }
            },
        );
    }

    /// Keeps playlists this session created that Apple has not listed yet.
    pub(crate) fn reconcile_library_playlists(&mut self) {
        self.playlist_order_cache.get_mut().clear();
        let pending = pending_playlists(self);
        let session = self.session_playlists.clone();
        if let Load::Ready(list) = &mut self.lib_playlists {
            prepend_missing(list, session);
            prepend_missing(list, pending);
        }
    }

    fn reveal_playlist(&mut self, id: &str) {
        if id.is_empty() || self.playlist_order.iter().any(|have| have == id) {
            return;
        }
        let at = self
            .playlist_order
            .iter()
            .position(|have| !self.is_playlist_pinned(have))
            .unwrap_or(self.playlist_order.len());
        self.playlist_order.insert(at, id.to_string());
        self.save_soon();
    }

    fn finish_new_playlist(
        &mut self,
        pending: &str,
        title: &str,
        outcome: playlist_save::SaveOutcome,
    ) {
        match outcome {
            playlist_save::SaveOutcome::Created(playlist, missing) => {
                self.reconcile_created(pending, *playlist, missing.is_none());
                // Preserve both the confirmed prefix and the unconfirmed suffix from
                // the request. A refresh can remove the optimistic entry at any time.
                if let Some((list, error)) = missing {
                    self.offer_rest(list, &error);
                }
            }
            playlist_save::SaveOutcome::ResponseUncertain(error) => {
                self.finish_playlist_create_uncertain(pending, title, &error);
            }
        }
    }

    fn finish_playlist_create_uncertain(
        &mut self,
        pending: &str,
        title: &str,
        err: &lyra_core::Error,
    ) {
        self.forget_playlist(pending);
        self.handle_playlist_create_uncertain(title, err);
    }

    fn reconcile_created(&mut self, pending: &str, mut created: Playlist, fill_tracks: bool) {
        if created.id.trim().is_empty() {
            let title = self
                .playlists
                .get(pending)
                .and_then(Load::ready)
                .map(|playlist| playlist.title.clone())
                .unwrap_or_default();
            let err = lyra_core::Error::Other(tr!("playlist.no_id").into());
            self.finish_playlist_create_uncertain(pending, &title, &err);
            return;
        }
        if let Some(opt) = self.playlists.get(pending).and_then(Load::ready).cloned() {
            if fill_tracks && created.tracks.is_empty() {
                created.tracks = opt.tracks;
            }
            if created.title.trim().is_empty() {
                created.title = opt.title;
            }
            created.description = created.description.or(opt.description);
            created.artwork = created.artwork.or(opt.artwork);
        }
        created.is_library = true;
        for track in &mut created.tracks {
            track.source = Some(lyra_core::PlaySource::Playlist(created.id.clone()));
        }
        self.want_art(created.artwork.as_ref(), crate::art::LARGE);
        self.want_arts(
            created.tracks.iter().map(|t| t.artwork.as_ref()),
            crate::art::SMALL,
            16,
        );
        self.rename_playlist(pending, &created.id);
        if pending != created.id {
            self.playlists.remove(pending);
        }
        self.playlists
            .insert(created.id.clone(), Load::Ready(created.clone()));
        if let Load::Ready(list) = &mut self.lib_playlists {
            list.retain(|playlist| playlist.id != pending || playlist.id == created.id);
            upsert_playlist(list, created.clone());
            self.playlist_order_cache.get_mut().clear();
        }
        upsert_playlist(&mut self.session_playlists, created);
    }

    fn revert_created(&mut self, pending: &str) {
        let saved = self.playlists.get(pending).and_then(Load::ready).cloned();
        self.forget_playlist(pending);
        if let Some(playlist) = saved {
            self.new_playlist = Some(NewPlaylistEditor {
                name: TextEdit::new(&playlist.title),
                description: TextEdit::new(playlist.description.as_deref().unwrap_or("")),
                tracks: playlist.tracks,
            });
        }
    }

    fn forget_playlist(&mut self, id: &str) {
        self.playlists.remove(id);
        if let Load::Ready(list) = &mut self.lib_playlists {
            list.retain(|playlist| playlist.id != id);
            self.playlist_order_cache.get_mut().clear();
        }
        self.playlist_order.retain(|have| have != id);
        self.pinned_playlists.retain(|have| have != id);
        self.track_order.remove(id);
        self.session_playlists.retain(|playlist| playlist.id != id);
        self.remove_history_pages(|page| is_playlist_page(page, id));
        self.save_soon();
    }

    fn rename_playlist(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let rewrite = |ids: &mut Vec<String>| {
            for id in ids.iter_mut() {
                if id == from {
                    *id = to.to_string();
                }
            }
            let mut seen = HashSet::new();
            ids.retain(|id| seen.insert(id.clone()));
        };
        rewrite(&mut self.playlist_order);
        rewrite(&mut self.pinned_playlists);
        if let Some(order) = self.track_order.remove(from) {
            self.track_order.entry(to.to_string()).or_insert(order);
        }
        let rewrite_page = |page: &mut Page| {
            if let Page::Playlist(id) = page
                && id == from
            {
                *id = to.to_string();
            }
        };
        let rewrite_match = |matched: &mut Option<String>| {
            if let Some(mid) = matched.as_deref()
                && let Some(prefix) = mid.strip_suffix(from)
                && prefix.ends_with(':')
            {
                *matched = Some(format!("{prefix}{to}"));
            }
        };
        rewrite_page(&mut self.page);
        rewrite_match(&mut self.hero_match);
        for page in &mut self.back {
            rewrite_page(page);
        }
        for meta in &mut self.back_meta {
            rewrite_match(&mut meta.hero_match);
        }
        for page in &mut self.fwd {
            rewrite_page(page);
        }
        for meta in &mut self.fwd_meta {
            rewrite_match(&mut meta.hero_match);
        }
    }

    /// Appends to the open playlist and prunes legacy local ordering for server-backed edits.
    /// Returns how many songs were there before, when the playlist is open.
    pub(super) fn append_tracks(&mut self, id: &str, tracks: &[Track]) -> Option<usize> {
        let before = {
            let Some(Load::Ready(playlist)) = self.playlists.get_mut(id) else {
                return None;
            };
            let before = playlist.tracks.len();
            playlist
                .tracks
                .extend(tracks.iter().cloned().map(|mut track| {
                    track.source = Some(lyra_core::PlaySource::Playlist(id.into()));
                    track
                }));
            before
        };
        self.clear_local_playlist_order(id);
        Some(before)
    }

    fn revert_added(&mut self, id: &str, added: &[Track], before: Option<usize>) {
        if let Some(Load::Ready(playlist)) = self.playlists.get_mut(id) {
            if let Some(before) = before
                && playlist.tracks.len() >= before + added.len()
                && playlist.tracks[before..before + added.len()]
                    .iter()
                    .zip(added)
                    .all(|(have, want)| have.id == want.id)
            {
                playlist.tracks.truncate(before);
            } else {
                for track in added.iter().rev() {
                    if let Some(index) = playlist.tracks.iter().rposition(|row| row.id == track.id)
                    {
                        playlist.tracks.remove(index);
                    }
                }
            }
        }
        self.clear_local_playlist_order(id);
    }
}

pub(super) fn is_pending_playlist(id: &str) -> bool {
    id.starts_with(PENDING_PREFIX)
}

fn pending_playlists(s: &Lyra) -> Vec<Playlist> {
    let mut ids: Vec<_> = s
        .playlists
        .keys()
        .filter(|id| id.starts_with(PENDING_PREFIX))
        .cloned()
        .collect();
    ids.sort();
    ids.into_iter()
        .filter_map(|id| s.playlists.get(&id).and_then(Load::ready).cloned())
        .collect()
}

fn prepend_missing(list: &mut Vec<Playlist>, extra: Vec<Playlist>) {
    for playlist in extra.into_iter().rev() {
        if !list.iter().any(|have| have.id == playlist.id) {
            list.insert(0, playlist);
        }
    }
}

fn upsert_playlist(list: &mut Vec<Playlist>, playlist: Playlist) {
    if let Some(slot) = list.iter_mut().find(|have| have.id == playlist.id) {
        *slot = playlist;
    } else {
        list.insert(0, playlist);
    }
}

fn is_playlist_page(page: &Page, id: &str) -> bool {
    matches!(page, Page::Playlist(have) if have == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use lyra_core::{Credentials, Track};

    fn song(id: &str) -> Track {
        Track {
            id: id.into(),
            title: "Halo".into(),
            ..Track::default()
        }
    }

    #[test]
    fn create_reconciles_the_optimistic_playlist() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        let before = lyra.lib_playlists.ready().unwrap().len();
        lyra.open_new_playlist(vec![song("42")]);
        lyra.new_playlist.as_mut().unwrap().name = TextEdit::new("  Harbour Lights  ");
        lyra.new_playlist.as_mut().unwrap().description = TextEdit::new("  Night  ");
        lyra.submit_new_playlist();
        assert!(lyra.new_playlist.is_none());
        let Page::Playlist(id) = &lyra.page else {
            panic!("expected the new playlist, got {:?}", lyra.page);
        };
        let id = id.clone();
        assert!(id.starts_with("p.mock-"), "{id}");
        assert!(
            !lyra
                .playlists
                .keys()
                .any(|key| key.starts_with(PENDING_PREFIX))
        );
        let playlist = lyra.playlists[&id].ready().unwrap();
        assert_eq!(playlist.title, "Harbour Lights");
        assert_eq!(playlist.description.as_deref(), Some("Night"));
        assert_eq!(playlist.tracks.len(), 1);
        assert!(playlist.can_edit);
        assert_eq!(lyra.lib_playlists.ready().unwrap().len(), before + 1);
        assert_eq!(lyra.ordered_playlists()[0].id, id);
    }

    #[test]
    fn create_reverts_when_the_catalog_refuses() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        let page = lyra.page.clone();
        let before = lyra.lib_playlists.ready().unwrap().len();
        lyra.open_new_playlist(vec![song("42")]);
        lyra.new_playlist.as_mut().unwrap().name = TextEdit::new("fail-create");
        lyra.submit_new_playlist();
        assert_eq!(lyra.page, page);
        assert_eq!(lyra.lib_playlists.ready().unwrap().len(), before);
        assert!(
            lyra.playlists
                .keys()
                .all(|id| !id.starts_with(PENDING_PREFIX))
        );
        assert!(
            !lyra
                .lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|playlist| playlist.title == "fail-create")
        );
        let editor = lyra.new_playlist.as_ref().expect("the sheet comes back");
        assert_eq!(editor.name.text, "fail-create");
        assert_eq!(editor.tracks.len(), 1);
        let toast = lyra.toast.as_ref().expect("a failed create says so");
        assert!(toast.text.starts_with("Could not create playlist"));
    }

    #[test]
    fn create_preserves_playlist_and_offers_reconcile_when_tracks_unconfirmed() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.open_new_playlist(vec![song("42"), song("43")]);
        lyra.new_playlist.as_mut().unwrap().name =
            TextEdit::new(lyra_core::mock::CREATE_TRACKS_INCOMPLETE);
        lyra.submit_new_playlist();
        assert!(
            lyra.new_playlist.is_none(),
            "a created playlist must not reopen the draft and invite a duplicate"
        );
        let Page::Playlist(id) = &lyra.page else {
            panic!("expected the created playlist, got {:?}", lyra.page);
        };
        assert!(!id.starts_with(PENDING_PREFIX));
        let id = id.clone();
        let playlist = lyra.playlists[&id].ready().unwrap().clone();
        assert_eq!(playlist.title, lyra_core::mock::CREATE_TRACKS_INCOMPLETE);
        assert!(
            playlist.tracks.is_empty(),
            "unconfirmed tracks must not be shown as created"
        );
        assert!(lyra.can_add_rest(&id));
        let toast = lyra.toast.as_ref().expect("uncertain result is exposed");
        assert_eq!(toast.kind, crate::app::ToastKind::Error);
        assert!(
            toast.text.contains("Created") && toast.text.contains("couldn’t be confirmed"),
            "{}",
            toast.text
        );
        assert_eq!(toast.action, Some(crate::app::ToastAction::AddRest));

        let created_on_server: Vec<_> = lyra
            .be
            .catalog
            .library_playlists()
            .unwrap()
            .into_iter()
            .filter(|playlist| playlist.title == lyra_core::mock::CREATE_TRACKS_INCOMPLETE)
            .collect();
        assert_eq!(created_on_server.len(), 1);
        // Explicit Add Rest reconciles with the real snapshot and recovers an empty playlist
        // without retrying automatically before the user asks.
        lyra.add_rest_of_last_playlist();
        assert!(!lyra.can_add_rest(&id));
        let server_tracks = lyra.be.catalog.playlist(&id).unwrap().tracks;
        assert_eq!(
            server_tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["42", "43"]
        );
        assert_eq!(
            lyra.playlists[&id]
                .ready()
                .unwrap()
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["42", "43"]
        );
        assert!(
            lyra.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("Added the rest"))
        );
    }

    #[test]
    fn refresh_during_pending_create_keeps_requested_tracks_for_add_rest() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.defer_spawns = true;
        lyra.open_new_playlist(vec![song("42"), song("43")]);
        lyra.new_playlist.as_mut().unwrap().name =
            TextEdit::new(lyra_core::mock::CREATE_TRACKS_INCOMPLETE);
        lyra.submit_new_playlist();
        let create = lyra.deferred_spawns.remove(0);
        let Page::Playlist(pending) = &lyra.page else {
            panic!("expected the pending playlist, got {:?}", lyra.page);
        };
        assert!(pending.starts_with(PENDING_PREFIX));
        let pending = pending.clone();

        lyra.refresh();
        assert!(
            lyra.playlists
                .get(&pending)
                .and_then(Load::ready)
                .is_some_and(|playlist| playlist.tracks.len() == 2),
            "Refresh must keep the pending create's requested songs"
        );
        lyra.deferred_spawns.clear();

        lyra.defer_spawns = false;
        create(&mut lyra);
        let Page::Playlist(id) = &lyra.page else {
            panic!("expected the created playlist, got {:?}", lyra.page);
        };
        assert!(!id.starts_with(PENDING_PREFIX));
        let id = id.clone();
        assert!(lyra.can_add_rest(&id));
        lyra.add_rest_of_playlist(&id);
        assert!(!lyra.can_add_rest(&id));
        let server_tracks = lyra.be.catalog.playlist(&id).unwrap().tracks;
        assert_eq!(
            server_tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["42", "43"]
        );
        assert_eq!(
            lyra.playlists[&id]
                .ready()
                .unwrap()
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["42", "43"]
        );
    }

    #[test]
    fn create_unreadable_response_refreshes_without_reopening_draft_or_resubmitting() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.open_new_playlist(vec![song("42")]);
        lyra.new_playlist.as_mut().unwrap().name =
            TextEdit::new(lyra_core::mock::CREATE_RESPONSE_UNREADABLE);
        lyra.submit_new_playlist();
        assert!(lyra.new_playlist.is_none());
        assert!(
            lyra.playlists
                .keys()
                .all(|key| !key.starts_with(PENDING_PREFIX))
        );
        assert_eq!(
            lyra.lib_playlists
                .ready()
                .unwrap()
                .iter()
                .filter(|playlist| playlist.title == lyra_core::mock::CREATE_RESPONSE_UNREADABLE)
                .count(),
            1,
            "the refresh finds the server playlist instead of resubmitting"
        );
        let toast = lyra.toast.as_ref().expect("unreadable response is exposed");
        assert!(
            toast.text.contains("response couldn’t be read")
                && toast.text.contains("Refreshed the library"),
            "{}",
            toast.text
        );
        assert_eq!(toast.action, None);
        // The sheet is not restored, so calling submit again cannot create a duplicate.
        lyra.submit_new_playlist();
        assert_eq!(
            lyra.be
                .catalog
                .library_playlists()
                .unwrap()
                .iter()
                .filter(|playlist| playlist.title == lyra_core::mock::CREATE_RESPONSE_UNREADABLE)
                .count(),
            1
        );
    }

    #[test]
    fn blank_name_keeps_the_sheet_open() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.open_new_playlist(Vec::new());
        lyra.new_playlist.as_mut().unwrap().name = TextEdit::new("   ");
        lyra.submit_new_playlist();
        assert!(lyra.new_playlist.is_some());
        assert!(!matches!(lyra.page, Page::Playlist(_)));
    }

    #[test]
    fn add_appends_for_editable_playlists_and_reverts() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.load_playlist("pl-0");
        let before = lyra.playlists["pl-0"].ready().unwrap().tracks.len();
        lyra.add_tracks_to_playlist("pl-0", vec![song("99")]);
        let tracks = &lyra.playlists["pl-0"].ready().unwrap().tracks;
        assert_eq!(tracks.len(), before + 1);
        assert_eq!(tracks.last().unwrap().id, "99");
        let server = lyra.be.catalog.playlist("pl-0").unwrap().tracks;
        assert_eq!(server.len(), before + 1);
        assert_eq!(server.last().unwrap().id, "99");

        lyra.load_playlist("pl-3");
        let curated = lyra.playlists["pl-3"].ready().unwrap().tracks.len();
        lyra.add_tracks_to_playlist("pl-3", vec![song("99")]);
        assert_eq!(
            lyra.playlists["pl-3"].ready().unwrap().tracks.len(),
            curated,
            "New Music Mix is not editable"
        );
        lyra.add_tracks_to_playlist("pl-fav", vec![song("99")]);

        lyra.toast = None;
        lyra.add_tracks_to_playlist("pl-0", vec![song("fail-track")]);
        let tracks = &lyra.playlists["pl-0"].ready().unwrap().tracks;
        assert_eq!(tracks.len(), before + 1);
        assert!(tracks.iter().all(|track| track.id != "fail-track"));
        let toast = lyra.toast.as_ref().expect("a failed add says so");
        assert!(toast.text.starts_with("Could not add to playlist"));
        let server = lyra.be.catalog.playlist("pl-0").unwrap().tracks;
        assert_eq!(server.len(), before + 1);
        assert!(server.iter().all(|track| track.id != "fail-track"));
    }

    #[test]
    fn add_follows_server_order_and_undoes_failed_append() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.load_playlist("pl-0");
        let count = lyra.playlists["pl-0"].ready().unwrap().tracks.len();
        assert!(count > 1);
        lyra.move_playlist_track("pl-0", 0, count - 1);
        assert!(!lyra.has_custom_order("pl-0"));
        let moved_ids: Vec<_> = lyra.playlists["pl-0"]
            .ready()
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.clone())
            .collect();
        let server_ids: Vec<_> = lyra
            .be
            .catalog
            .playlist("pl-0")
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.clone())
            .collect();
        assert_eq!(server_ids, moved_ids, "reorder persists on the server");
        lyra.add_tracks_to_playlist("pl-0", vec![song("77")]);
        let shown = &lyra.playlists["pl-0"].ready().unwrap().tracks;
        assert_eq!(shown.last().unwrap().id, "77");
        assert_eq!(
            lyra.be
                .catalog
                .playlist("pl-0")
                .unwrap()
                .tracks
                .last()
                .unwrap()
                .id,
            "77"
        );
        assert!(!lyra.has_custom_order("pl-0"));

        lyra.add_tracks_to_playlist("pl-0", vec![song("fail-track")]);
        assert!(
            lyra.playlists["pl-0"]
                .ready()
                .unwrap()
                .tracks
                .iter()
                .all(|track| track.id != "fail-track")
        );
        assert_eq!(
            lyra.playlists["pl-0"]
                .ready()
                .unwrap()
                .tracks
                .last()
                .unwrap()
                .id,
            "77"
        );
        assert_eq!(
            lyra.be
                .catalog
                .playlist("pl-0")
                .unwrap()
                .tracks
                .iter()
                .filter(|track| track.id == "fail-track")
                .count(),
            0
        );
    }

    fn app_with_playlist(title: &str, tracks: Vec<Track>) -> (Lyra, String) {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        let made = lyra
            .be
            .catalog
            .create_library_playlist(title, None, &tracks)
            .unwrap();
        let id = made.id.clone();
        lyra.load_library_playlists();
        lyra.load_playlist(&id);
        lyra.go(Page::Playlist(id.clone()));
        (lyra, id)
    }

    fn ids(lyra: &Lyra, id: &str) -> Vec<String> {
        lyra.playlists[id]
            .ready()
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    fn server_ids(lyra: &Lyra, id: &str) -> Vec<String> {
        lyra.be
            .catalog
            .playlist(id)
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    #[test]
    fn failed_second_append_batch_reloads_the_accepted_prefix() {
        let (mut lyra, id) = app_with_playlist("Partial", vec![song("first")]);
        let mut tracks: Vec<_> = (0..150).map(|i| song(&format!("new-{i}"))).collect();
        tracks[120] = song("fail-track");
        lyra.add_tracks_to_playlist(&id, tracks);
        let saved = server_ids(&lyra, &id);
        assert_eq!(saved.len(), 101);
        assert_eq!(saved.last().unwrap(), "new-99");
        assert_eq!(ids(&lyra, &id), saved);
    }

    #[test]
    fn large_playlist_create_and_append_batch_in_chunks_of_100() {
        use lyra_core::{
            Album, Artist, Catalog, Item, LibraryAdd, Lyrics, Playlist, SearchResults, Shelf,
        };
        use std::sync::{Arc, Mutex};

        struct BatchSpyCatalog {
            inner: lyra_core::mock::MockCatalog,
            create_sizes: Mutex<Vec<usize>>,
            append_sizes: Mutex<Vec<usize>>,
        }

        impl Catalog for BatchSpyCatalog {
            fn home(&self) -> lyra_core::Result<Vec<Shelf>> {
                self.inner.home()
            }
            fn search(&self, q: &str) -> lyra_core::Result<SearchResults> {
                self.inner.search(q)
            }
            fn suggestions(&self, q: &str) -> lyra_core::Result<Vec<String>> {
                self.inner.suggestions(q)
            }
            fn album(&self, id: &str) -> lyra_core::Result<Album> {
                self.inner.album(id)
            }
            fn playlist(&self, id: &str) -> lyra_core::Result<Playlist> {
                self.inner.playlist(id)
            }
            fn artist(&self, id: &str) -> lyra_core::Result<Artist> {
                self.inner.artist(id)
            }
            fn lyrics(&self, id: &str) -> lyra_core::Result<Lyrics> {
                self.inner.lyrics(id)
            }
            fn library_playlists(&self) -> lyra_core::Result<Vec<Playlist>> {
                self.inner.library_playlists()
            }
            fn library_albums(&self) -> lyra_core::Result<Vec<Album>> {
                self.inner.library_albums()
            }
            fn library_songs(&self, offset: usize) -> lyra_core::Result<Vec<Track>> {
                self.inner.library_songs(offset)
            }
            fn recently_played(&self) -> lyra_core::Result<Vec<Item>> {
                self.inner.recently_played()
            }
            fn recently_added(&self) -> lyra_core::Result<Vec<Item>> {
                self.inner.recently_added()
            }
            fn add_to_library(&self, kind: LibraryAdd, id: &str) -> lyra_core::Result<()> {
                self.inner.add_to_library(kind, id)
            }
            fn library_artists(&self) -> lyra_core::Result<Vec<Artist>> {
                self.inner.library_artists()
            }
            fn library_artist(&self, id: &str) -> lyra_core::Result<Artist> {
                self.inner.library_artist(id)
            }
            fn made_for_you(&self) -> lyra_core::Result<Vec<Playlist>> {
                self.inner.made_for_you()
            }
            fn image(&self, url: &str) -> lyra_core::Result<Vec<u8>> {
                self.inner.image(url)
            }
            fn create_library_playlist(
                &self,
                name: &str,
                desc: Option<&str>,
                tracks: &[Track],
            ) -> lyra_core::Result<Playlist> {
                self.create_sizes.lock().unwrap().push(tracks.len());
                self.inner.create_library_playlist(name, desc, tracks)
            }
            fn add_playlist_tracks(&self, id: &str, tracks: &[Track]) -> lyra_core::Result<()> {
                self.append_sizes.lock().unwrap().push(tracks.len());
                self.inner.add_playlist_tracks(id, tracks)
            }
        }

        fn spy_backend() -> (Backend, Arc<BatchSpyCatalog>) {
            let spy = Arc::new(BatchSpyCatalog {
                inner: lyra_core::mock::MockCatalog::default(),
                create_sizes: Mutex::new(Vec::new()),
                append_sizes: Mutex::new(Vec::new()),
            });
            let mut be = Backend::mock();
            be.catalog = spy.clone();
            (be, spy)
        }

        // Creating with 150 tracks sends the first 100 with the create and appends [50].
        let (be, spy) = spy_backend();
        let mut lyra = Lyra::new(be, Saved::default());
        lyra.sync = true;
        lyra.boot();
        let created_tracks: Vec<Track> = (0..150).map(|i| song(&format!("new-{i}"))).collect();
        let created_ids: Vec<String> = created_tracks.iter().map(|t| t.id.clone()).collect();
        lyra.open_new_playlist(created_tracks);
        lyra.new_playlist.as_mut().unwrap().name = TextEdit::new("Long Mix");
        lyra.submit_new_playlist();
        assert_eq!(spy.create_sizes.lock().unwrap().as_slice(), &[100]);
        assert_eq!(spy.append_sizes.lock().unwrap().as_slice(), &[50]);
        let Page::Playlist(id) = &lyra.page else {
            panic!("expected the created playlist, got {:?}", lyra.page);
        };
        let id = id.clone();
        assert_eq!(ids(&lyra, &id), created_ids);
        assert_eq!(server_ids(&lyra, &id), created_ids);

        // Appending 150 tracks sends ordered chunks [100, 50].
        let (be, spy) = spy_backend();
        let mut lyra = Lyra::new(be, Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.load_playlist("pl-0");
        let mut expected_server = server_ids(&lyra, "pl-0");
        let mut expected_local = ids(&lyra, "pl-0");
        let added: Vec<Track> = (0..150).map(|i| song(&format!("add-{i}"))).collect();
        let added_ids: Vec<String> = added.iter().map(|t| t.id.clone()).collect();
        expected_server.extend(added_ids.iter().cloned());
        expected_local.extend(added_ids);
        lyra.add_tracks_to_playlist("pl-0", added);
        assert_eq!(spy.append_sizes.lock().unwrap().as_slice(), &[100, 50]);
        assert_eq!(server_ids(&lyra, "pl-0"), expected_server);
        assert_eq!(ids(&lyra, "pl-0"), expected_local);
    }

    #[test]
    fn reorder_and_remove_rewrite_server_list_and_preserve_duplicate_copies() {
        let tracks = vec![song("1"), song("2"), song("1"), song("3")];
        let (mut lyra, id) = app_with_playlist("Editable", tracks);
        assert!(lyra.can_reorder(&id));
        assert!(lyra.can_remove_playlist_track(&id));

        lyra.move_playlist_track(&id, 0, 3);
        assert_eq!(ids(&lyra, &id), ["2", "1", "3", "1"]);
        assert_eq!(server_ids(&lyra, &id), ["2", "1", "3", "1"]);
        assert!(!lyra.has_custom_order(&id));

        // Removing index 0 removes exactly one occurrence and leaves the other copies.
        lyra.remove_playlist_track(&id, 0);
        assert_eq!(ids(&lyra, &id), ["1", "3", "1"]);
        assert_eq!(server_ids(&lyra, &id), ["1", "3", "1"]);
        lyra.remove_playlist_track(&id, 2);
        assert_eq!(ids(&lyra, &id), ["1", "3"]);
        assert_eq!(server_ids(&lyra, &id), ["1", "3"]);

        // Filtering/sorting changes displayed indices, so removal is refused there.
        lyra.set_playlist_track_sort(crate::sort::PlaylistSort::Title);
        assert!(!lyra.can_remove_playlist_track(&id));
        lyra.remove_playlist_track(&id, 0);
        assert_eq!(ids(&lyra, &id), ["1", "3"]);
        assert_eq!(server_ids(&lyra, &id), ["1", "3"]);
        lyra.set_playlist_track_sort(crate::sort::PlaylistSort::Title);
        lyra.set_playlist_track_sort(crate::sort::PlaylistSort::Manual);
        assert!(lyra.can_remove_playlist_track(&id));

        // Read-only library mixes and Favorite Songs are refused.
        lyra.load_playlist("pl-3");
        assert!(!lyra.can_edit_playlist("pl-3"));
        assert!(!lyra.can_remove_playlist_track("pl-3"));
        assert!(!lyra.can_delete_playlist("pl-3"));
        assert!(!lyra.can_reorder("pl-fav"));
        assert!(!lyra.can_edit_playlist("pl-fav"));

        // Offline mode never sends an edit and disables mutations.
        lyra.offline_mode = true;
        assert!(!lyra.can_remove_playlist_track(&id));
        assert!(!lyra.can_delete_playlist(&id));
        assert!(!lyra.can_reorder(&id));
        let before = ids(&lyra, &id);
        lyra.move_playlist_track(&id, 0, 1);
        lyra.remove_playlist_track(&id, 0);
        assert_eq!(ids(&lyra, &id), before);
        assert_eq!(server_ids(&lyra, &id), before);
    }

    #[test]
    fn rejected_rewrite_rolls_back_and_reloads_changed_server_snapshot() {
        let (mut lyra, failed) = app_with_playlist(
            lyra_core::mock::FAIL_PLAYLIST_REPLACE,
            vec![song("a"), song("b")],
        );
        lyra.move_playlist_track(&failed, 0, 1);
        assert_eq!(ids(&lyra, &failed), ["a", "b"]);
        assert_eq!(server_ids(&lyra, &failed), ["a", "b"]);
        assert!(!lyra.is_playlist_write_pending(&failed));
        assert!(!lyra.has_custom_order(&failed));
        let toast = lyra.toast.as_ref().expect("failure feedback");
        assert_eq!(toast.kind, crate::app::ToastKind::Error);
        assert!(toast.text.contains("Could not save playlist order"));
        assert!(lyra.can_reorder(&failed), "a later retry is possible");

        let (mut lyra, conflict) = app_with_playlist(
            lyra_core::mock::FAIL_PLAYLIST_CONFLICT,
            vec![song("a"), song("b"), song("c")],
        );
        lyra.track_order.insert(conflict.clone(), vec!["c".into()]);
        lyra.move_playlist_track(&conflict, 0, 2);
        // The mock moved the server list while we edited; rollback reloads server truth.
        assert_eq!(ids(&lyra, &conflict), ["c", "b", "a"]);
        assert_eq!(server_ids(&lyra, &conflict), ["c", "b", "a"]);
        assert!(!lyra.is_playlist_write_pending(&conflict));
        assert!(!lyra.has_custom_order(&conflict));
        let toast = lyra.toast.as_ref().expect("conflict feedback");
        assert_eq!(toast.kind, crate::app::ToastKind::Error);
        assert!(toast.text.contains("changed on another device"));
        assert!(lyra.playlists[&conflict].ready().is_some());
    }

    #[test]
    fn epoch_guard_cancels_rewrite_after_get_without_replacing_server_tracks() {
        let (mut lyra, id) = app_with_playlist("Guarded", vec![song("a"), song("b")]);
        let old_epoch = lyra.settings.epoch();
        let (_, expected) = lyra.be.catalog.playlist_for_update(&id).unwrap();
        let desired = vec![expected[1].clone(), expected[0].clone()];

        lyra.sign_out();
        assert!(!old_epoch.current(), "sign-out advances the account epoch");

        assert!(matches!(
            lyra.be
                .catalog
                .edit_library_playlist_tracks_guarded(&id, &expected, &desired, &|| {
                    ensure_epoch_current(&old_epoch)
                }),
            Err(lyra_core::Error::Unauthorized)
        ));
        assert_eq!(server_ids(&lyra, &id), ["a", "b"]);
        assert_eq!(
            lyra.be.catalog.playlist_for_update(&id).unwrap().1,
            expected
        );
    }

    #[test]
    fn delete_requires_confirmation_prunes_state_and_keeps_rows_on_failure() {
        let (mut lyra, id) = app_with_playlist("Delete me", vec![song("a"), song("b")]);
        lyra.toggle_playlist_pin(&id);
        lyra.track_order
            .insert(id.clone(), vec!["b".into(), "a".into()]);
        lyra.session_playlists.push(Playlist {
            id: id.clone(),
            title: "Delete me".into(),
            ..Default::default()
        });
        lyra.go(Page::Home);
        lyra.fwd = vec![Page::Playlist(id.clone())];

        lyra.open_delete_playlist(&id);
        assert!(lyra.delete_playlist_prompt.is_some());
        assert!(lyra.has_open_modal());
        assert!(lyra.can_delete_playlist(&id));
        lyra.cancel_delete_playlist();
        assert!(lyra.delete_playlist_prompt.is_none());
        assert!(lyra.playlists.contains_key(&id));
        assert!(server_ids(&lyra, &id).len() == 2);

        lyra.open_delete_playlist(&id);
        lyra.confirm_delete_playlist();
        assert!(lyra.delete_playlist_prompt.is_none());
        assert!(!lyra.playlists.contains_key(&id));
        assert!(
            !lyra
                .lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|p| p.id == id)
        );
        assert!(!lyra.pinned_playlists.iter().any(|p| p == &id));
        assert!(!lyra.playlist_order.iter().any(|p| p == &id));
        assert!(!lyra.track_order.contains_key(&id));
        assert!(!lyra.session_playlists.iter().any(|p| p.id == id));
        assert!(!lyra.back.iter().any(|p| *p == Page::Playlist(id.clone())));
        assert!(!lyra.fwd.iter().any(|p| *p == Page::Playlist(id.clone())));
        assert!(
            lyra.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Deleted"))
        );
        assert!(matches!(
            lyra.be.catalog.playlist(&id),
            Err(lyra_core::Error::NotFound)
        ));

        // Read-only, Favorite Songs and offline deletes never even open a prompt.
        for blocked in ["pl-3", "pl-fav"] {
            lyra.open_delete_playlist(blocked);
            assert!(lyra.delete_playlist_prompt.is_none());
            assert!(lyra.be.catalog.playlist(blocked).is_ok());
        }
        let (mut lyra, keep) =
            app_with_playlist(lyra_core::mock::FAIL_PLAYLIST_DELETE, vec![song("a")]);
        lyra.open_delete_playlist(&keep);
        lyra.confirm_delete_playlist();
        assert!(lyra.playlists.contains_key(&keep));
        assert_eq!(server_ids(&lyra, &keep), ["a"]);
        assert!(!lyra.is_playlist_write_pending(&keep));
        let toast = lyra.toast.as_ref().expect("delete failure feedback");
        assert_eq!(toast.kind, crate::app::ToastKind::Error);
        assert!(toast.text.contains("Could not delete playlist"));

        lyra.offline_mode = true;
        lyra.open_delete_playlist(&keep);
        assert!(lyra.delete_playlist_prompt.is_none());
    }

    #[test]
    fn delete_completion_invalidates_a_delayed_library_list_refresh() {
        let (mut lyra, id) = app_with_playlist("Delete during refresh", vec![song("a")]);
        lyra.startup.force_refresh = true;
        lyra.load_library_playlists();
        lyra.startup.force_refresh = false;
        assert!(
            lyra.lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|playlist| playlist.id == id)
        );

        // Simulate a startup snapshot refresh already in flight when the delete finishes.
        lyra.defer_spawns = true;
        lyra.startup.force_refresh = true;
        lyra.load_library_playlists();
        lyra.startup.force_refresh = false;
        let stale_list_refresh = lyra.deferred_spawns.remove(0);
        lyra.deferred_spawns.clear();

        lyra.open_delete_playlist(&id);
        lyra.confirm_delete_playlist();
        let delete_completion = lyra.deferred_spawns.remove(0);
        lyra.defer_spawns = false;
        delete_completion(&mut lyra);
        assert!(!lyra.playlists.contains_key(&id));
        assert!(
            !lyra
                .lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|playlist| playlist.id == id)
        );

        stale_list_refresh(&mut lyra);
        assert!(!lyra.playlists.contains_key(&id));
        assert!(
            !lyra
                .lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|playlist| playlist.id == id),
            "a library list refresh started before the delete must not restore the playlist"
        );
    }

    #[test]
    fn concurrent_playlist_write_is_blocked_and_stale_account_callback_is_ignored() {
        let (mut lyra, id) = app_with_playlist("Busy", vec![song("a"), song("b")]);
        lyra.defer_spawns = true;
        lyra.move_playlist_track(&id, 0, 1);
        assert!(lyra.is_playlist_write_pending(&id));
        assert_eq!(ids(&lyra, &id), ["b", "a"]);
        assert_eq!(lyra.deferred_spawns.len(), 1);
        lyra.move_playlist_track(&id, 0, 1);
        lyra.remove_playlist_track(&id, 0);
        lyra.add_tracks_to_playlist(&id, vec![song("c")]);
        assert_eq!(
            lyra.deferred_spawns.len(),
            1,
            "a second mutation waits until the first finishes"
        );
        assert_eq!(ids(&lyra, &id), ["b", "a"]);
        assert!(
            lyra.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("still being saved"))
        );
        lyra.deferred_spawns.remove(0)(&mut lyra);
        assert!(!lyra.is_playlist_write_pending(&id));
        assert_eq!(ids(&lyra, &id), ["b", "a"]);

        // A completion from before an account switch must not touch the new session.
        lyra.go(Page::Home);
        lyra.defer_spawns = true;
        lyra.move_playlist_track(&id, 0, 1);
        let stale = lyra.deferred_spawns.remove(0);
        lyra.sign_out();
        assert!(!lyra.is_playlist_write_pending(&id));
        // Sign-out queues the player stop and the account sign-out (whose apply reloads the
        // account); drain and apply both in order before delivering the stale edit completion.
        let signout = std::mem::take(&mut lyra.deferred_spawns);
        for callback in signout {
            callback(&mut lyra);
        }
        let toast_before = lyra.toast.clone();
        stale(&mut lyra);
        assert_eq!(lyra.toast, toast_before);
        assert!(!lyra.is_playlist_write_pending(&id));
        assert!(!lyra.playlists.contains_key(&id));
    }

    #[test]
    fn signed_out_or_relinking_playlists_reject_mutations_without_writes() {
        let (mut lyra, id) = app_with_playlist("Locked", vec![song("a"), song("b")]);
        lyra.defer_spawns = true;
        let before_ids = ids(&lyra, &id);
        let before_server = server_ids(&lyra, &id);
        lyra.be.mock = false;
        lyra.settings.account = crate::app::AccountUi::SignedOut;
        lyra.settings.creds = Credentials::default();

        assert!(!lyra.can_edit_playlist(&id));
        assert!(!lyra.can_reorder(&id));
        assert!(!lyra.can_delete_playlist(&id));
        assert!(!lyra.can_remove_playlist_track(&id));
        lyra.move_playlist_track(&id, 0, 1);
        lyra.remove_playlist_track(&id, 0);
        lyra.add_tracks_to_playlist(&id, vec![song("c")]);
        lyra.delete_playlist_prompt = Some(DeletePlaylistPrompt {
            id: id.clone(),
            title: "Locked".into(),
            track_count: Some(2),
        });
        lyra.confirm_delete_playlist();
        assert!(lyra.deferred_spawns.is_empty());
        assert_eq!(ids(&lyra, &id), before_ids);
        assert_eq!(server_ids(&lyra, &id), before_server);

        // Relinking while the previous credentials still exist must still be rejected.
        lyra.settings.creds = Credentials {
            developer_token: "dev".into(),
            media_user_token: "old".into(),
            storefront: "us".into(),
        };
        lyra.settings.account = crate::app::AccountUi::Linking;
        assert!(!lyra.can_edit_playlist(&id));
        lyra.move_playlist_track(&id, 0, 1);
        lyra.remove_playlist_track(&id, 0);
        lyra.add_tracks_to_playlist(&id, vec![song("c")]);
        lyra.delete_playlist_prompt = Some(DeletePlaylistPrompt {
            id: id.clone(),
            title: "Locked".into(),
            track_count: Some(2),
        });
        lyra.confirm_delete_playlist();
        assert!(lyra.deferred_spawns.is_empty());
        assert_eq!(ids(&lyra, &id), before_ids);
        assert_eq!(server_ids(&lyra, &id), before_server);
        assert!(lyra.playlists.contains_key(&id));
    }

    #[test]
    fn signed_out_or_relinking_rejects_playlist_creation_before_optimistic_state() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.boot();
        lyra.defer_spawns = true;
        let before_page = lyra.page.clone();
        let before_playlists = lyra.lib_playlists.ready().unwrap().len();
        lyra.be.mock = false;
        lyra.settings.account = crate::app::AccountUi::SignedOut;
        lyra.settings.creds = Credentials::default();

        lyra.open_new_playlist(vec![song("42")]);
        lyra.new_playlist.as_mut().unwrap().name = TextEdit::new("Cannot create");
        lyra.submit_new_playlist();
        assert!(lyra.deferred_spawns.is_empty());
        assert_eq!(lyra.page, before_page);
        assert_eq!(lyra.lib_playlists.ready().unwrap().len(), before_playlists);
        assert!(
            lyra.playlists
                .keys()
                .all(|key| !key.starts_with(PENDING_PREFIX))
        );
        let editor = lyra.new_playlist.as_ref().expect("draft stays open");
        assert_eq!(editor.name.text, "Cannot create");
        assert!(
            lyra.toast
                .as_ref()
                .is_some_and(|toast| toast.kind == crate::app::ToastKind::Error)
        );

        lyra.settings.creds = Credentials {
            developer_token: "dev".into(),
            media_user_token: "old".into(),
            storefront: "us".into(),
        };
        lyra.settings.account = crate::app::AccountUi::Linking;
        lyra.submit_new_playlist();
        assert!(lyra.deferred_spawns.is_empty());
        assert!(lyra.new_playlist.is_some());
        assert!(
            lyra.playlists
                .keys()
                .all(|key| !key.starts_with(PENDING_PREFIX))
        );
    }

    #[test]
    fn stale_playlist_write_completion_cannot_clear_newer_token() {
        let (mut lyra, id) = app_with_playlist("Tokens", vec![song("a"), song("b")]);
        let old = lyra.begin_playlist_write(&id).expect("old token");
        // A lifecycle reset discarded the old entry and a new mutation acquired the playlist.
        let _ = lyra.playlist_write_pending.remove(&id);
        let newer = lyra.begin_playlist_write(&id).expect("newer token");
        assert!(
            lyra.end_playlist_write(&id, old).is_none(),
            "stale token must not end the newer write"
        );
        assert!(lyra.is_playlist_write_pending(&id));
        assert_eq!(lyra.playlist_write_pending[&id].token, newer);
        assert_eq!(lyra.end_playlist_write(&id, newer), Some(false));
        assert!(!lyra.is_playlist_write_pending(&id));
    }

    #[test]
    fn stale_epoch_completion_cannot_clear_newer_playlist_write() {
        let (mut lyra, id) = app_with_playlist("Reconnect", vec![song("a"), song("b")]);
        lyra.defer_spawns = true;
        lyra.move_playlist_track(&id, 0, 1);
        let stale = lyra.deferred_spawns.remove(0);
        lyra.sign_out();
        while !lyra.deferred_spawns.is_empty() {
            let callback = lyra.deferred_spawns.remove(0);
            callback(&mut lyra);
        }
        lyra.defer_spawns = false;
        lyra.settings.creds = Credentials {
            developer_token: "dev".into(),
            media_user_token: "new".into(),
            storefront: "us".into(),
        };
        lyra.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        lyra.be.mock = false;
        lyra.load_playlist(&id);
        assert!(lyra.playlists[&id].ready().is_some());

        lyra.defer_spawns = true;
        lyra.move_playlist_track(&id, 0, 1);
        assert!(lyra.is_playlist_write_pending(&id));
        let newer_ids = ids(&lyra, &id);
        let newer = lyra.deferred_spawns.remove(0);
        let toast_before = lyra.toast.clone();
        stale(&mut lyra);
        assert!(
            lyra.is_playlist_write_pending(&id),
            "stale epoch callback cannot clear the newer write"
        );
        assert_eq!(ids(&lyra, &id), newer_ids);
        assert_eq!(lyra.toast, toast_before);
        newer(&mut lyra);
        assert!(!lyra.is_playlist_write_pending(&id));
    }
}
