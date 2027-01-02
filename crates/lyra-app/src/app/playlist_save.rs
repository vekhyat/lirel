//! Saving a long list of songs as one Apple Music playlist.
//!
//! Apple takes 100 songs a request. When one in the
//! middle fails, the playlist stays with the first songs, and Lyra offers to add the rest.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use lyra_core::{CreatePlaylistOutcome, Error, Playlist, Track};

use super::account::AccountEpoch;
use super::{Load, Lyra, Toast, ToastAction, ToastKind};
use crate::backend::Backend;

const BATCH: usize = 100;
/// Apple shows added songs with a delay, and takes some from requests that seemed to fail. After
/// this long, what a playlist shows is taken as what it has.
const SETTLE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 30 });

/// A playlist that Apple Music may have only in part.
#[derive(Clone, Debug)]
pub struct Unfinished {
    id: String,
    title: String,
    confirmed: Vec<Track>,
    /// The songs Apple hasn't confirmed, in order.
    left: Vec<Track>,
    failed_at: Instant,
}

impl Unfinished {
    pub(super) fn playlist_id(&self) -> &str {
        &self.id
    }

    /// A created playlist whose initial tracks failed or could not be confirmed. All requested
    /// tracks remain unconfirmed until a fresh server read reconciles them.
    pub(super) fn created_incomplete(id: String, title: String, tracks: Vec<Track>) -> Self {
        Self {
            id,
            title,
            confirmed: Vec::new(),
            left: tracks,
            failed_at: Instant::now(),
        }
    }
}

pub(super) type Missing = Option<(Unfinished, Error)>;

/// Result of saving a playlist: a known created playlist (possibly with missing tracks), or a
/// server-accepted create whose response was unreadable and must be refreshed instead.
pub(super) enum SaveOutcome {
    Created(Box<Playlist>, Missing),
    ResponseUncertain(Error),
}

/// Creates a library playlist with all of `tracks`, or with the first ones and what is missing.
pub(super) fn create(
    be: &Backend,
    epoch: &AccountEpoch,
    name: &str,
    description: Option<&str>,
    tracks: &[Track],
) -> lyra_core::Result<SaveOutcome> {
    let (first, left) = tracks.split_at(tracks.len().min(BATCH));
    let outcome = epoch.request(|| {
        be.catalog
            .create_library_playlist_outcome(name, description, first)
    })?;
    let mut created = match outcome {
        CreatePlaylistOutcome::Complete(created) => created,
        CreatePlaylistOutcome::TracksIncomplete {
            mut playlist,
            error,
        } => {
            if playlist.id.trim().is_empty() {
                return Ok(SaveOutcome::ResponseUncertain(Error::Other(
                    "missing playlist id".into(),
                )));
            }
            if playlist.title.trim().is_empty() {
                playlist.title = name.trim().to_string();
            }
            let list = Unfinished::created_incomplete(
                playlist.id.clone(),
                playlist.title.clone(),
                tracks.to_vec(),
            );
            return Ok(SaveOutcome::Created(
                Box::new(playlist),
                Some((list, error)),
            ));
        }
        CreatePlaylistOutcome::ResponseUnreadable(error) => {
            return Ok(SaveOutcome::ResponseUncertain(error));
        }
    };
    if created.id.trim().is_empty() {
        return Ok(SaveOutcome::ResponseUncertain(Error::Other(
            "missing playlist id".into(),
        )));
    }
    if left.is_empty() {
        return Ok(SaveOutcome::Created(Box::new(created), None));
    }
    let missing = add(
        be,
        epoch,
        Unfinished {
            id: created.id.clone(),
            title: name.into(),
            confirmed: first.to_vec(),
            left: left.to_vec(),
            failed_at: Instant::now(),
        },
    );
    created.tracks = match &missing {
        Some((list, _)) => list.confirmed.clone(),
        None => tracks.to_vec(),
    };
    Ok(SaveOutcome::Created(Box::new(created), missing))
}

fn add(be: &Backend, epoch: &AccountEpoch, mut list: Unfinished) -> Missing {
    while !list.left.is_empty() {
        let next = list.left.len().min(BATCH);
        if let Err(err) =
            epoch.request(|| be.catalog.add_playlist_tracks(&list.id, &list.left[..next]))
        {
            log::warn!(
                "{} songs of a playlist not confirmed: {err}",
                list.left.len()
            );
            list.failed_at = Instant::now();
            return Some((list, err));
        }
        list.confirmed.extend(list.left.drain(..next));
    }
    None
}

/// Adds the songs that the playlist doesn't show. Call it `SETTLE` after an ambiguous write.
///
/// The fresh complete snapshot is authoritative: existing requested copies are preserved,
/// missing copies are appended, and unexpected changes make the snapshot conflict instead of
/// triggering a blind append. A playlist whose initial append failed may still be empty; an
/// explicit Add Rest can recover it because it has no previously confirmed batch to wait for.
fn finish(be: &Backend, epoch: &AccountEpoch, mut list: Unfinished) -> Missing {
    let shown = match epoch.request(|| be.catalog.playlist_for_update(&list.id)) {
        Ok((playlist, _)) => playlist.tracks,
        Err(err) => return Some((list, err)),
    };
    if !list.confirmed.is_empty() && shown.is_empty() {
        let err = Error::Other(tr!("playlist.still_saving").into());
        return Some((list, err));
    }
    let mut arrived = Copies::of(&shown);
    // A song can be in the list twice: each confirmed copy must still be present in the fresh
    // snapshot; a missing one is stale/conflicting, not something to append around.
    for track in &list.confirmed {
        if !arrived.take(track) {
            return Some((list, Error::Conflict));
        }
    }
    let mut received = list
        .left
        .iter()
        .map(|t| arrived.take(t))
        .collect::<Vec<_>>()
        .into_iter();
    // Any remaining server track is outside the requested/confirmed copies. Do not append
    // blindly over a list that changed elsewhere.
    if arrived.remaining() > 0 {
        return Some((list, Error::Conflict));
    }
    let (arrived_tracks, left) = list
        .left
        .into_iter()
        .partition(|_| received.next() == Some(true));
    list.left = left;
    list.confirmed.extend::<Vec<Track>>(arrived_tracks);
    add(be, epoch, list)
}

/// The copies of each song in a list, found by either ID and counted once.
struct Copies<'a> {
    by_id: HashMap<&'a str, Vec<usize>>,
    free: Vec<bool>,
}

impl<'a> Copies<'a> {
    fn of(tracks: &'a [Track]) -> Self {
        let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
        for (at, track) in tracks.iter().enumerate() {
            for id in ids(track) {
                by_id.entry(id).or_default().push(at);
            }
        }
        Self {
            by_id,
            free: vec![true; tracks.len()],
        }
    }

    /// Takes one copy of `track`, if there is one left.
    fn take(&mut self, track: &Track) -> bool {
        let found = ids(track)
            .filter_map(|id| self.by_id.get(id))
            .flatten()
            .find(|at| self.free[**at])
            .copied();
        if let Some(at) = found {
            self.free[at] = false;
        }
        found.is_some()
    }

    /// Copies from the snapshot not claimed by any expected or requested track.
    fn remaining(&self) -> usize {
        self.free.iter().filter(|&&free| free).count()
    }
}

/// A song from the catalog has one ID there and another in the library.
fn ids(track: &Track) -> impl Iterator<Item = &str> {
    [Some(track.id.as_str()), track.cloud_id.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

impl Lyra {
    /// Account-bound playlist creation: neither success nor failure from a previous
    /// session should write to the current library or present an Add Rest action.
    pub(super) fn spawn_playlist_create<T: Send + 'static>(
        &mut self,
        name: &'static str,
        failed: &'static str,
        work: impl FnOnce(&Backend, &AccountEpoch) -> lyra_core::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Lyra, T) + Send + 'static,
        undo: impl FnOnce(&mut Lyra) + Send + 'static,
    ) {
        // Signed-out and relinking sessions must not use stale or missing credentials.
        if !self.can_mutate_library_playlists() {
            undo(self);
            self.report_failure(failed, &Error::Unauthorized);
            return;
        }
        let epoch = self.settings.epoch();
        let worker_epoch = epoch.clone();
        self.spawn(
            name,
            move |be| work(be, &worker_epoch),
            move |s, result| {
                if !epoch.current() {
                    return false;
                }
                match result {
                    Ok(value) => done(s, value),
                    Err(err) => {
                        undo(s);
                        s.report_failure(failed, &err);
                    }
                }
                true
            },
        );
    }

    /// Whether songs are missing in this playlist. Its menu offers to add them, also after the
    /// message is gone.
    pub fn can_add_rest(&self, id: &str) -> bool {
        self.can_mutate_library_playlists()
            && self.unfinished_playlists.iter().any(|list| list.id == id)
    }

    /// Says that a playlist is incomplete and why, with a button that adds the rest unless the
    /// error ended the session.
    pub(super) fn offer_rest(&mut self, list: Unfinished, err: &Error) {
        let epoch = self.settings.epoch();
        self.note_session_error(err);
        // The rest can only be added in the session that made the playlist and while the
        // account session is settled.
        let can_add = epoch.current() && self.can_mutate_library_playlists();
        let text = if list.confirmed.is_empty() {
            tr!(
                "playlist.created_tracks_uncertain",
                title = list.title,
                error = crate::i18n::error(err)
            )
        } else {
            tr!(
                "playlist.confirmed_only",
                confirmed = list.confirmed.len(),
                total = list.confirmed.len() + list.left.len(),
                title = list.title,
                error = crate::i18n::error(err)
            )
        };
        self.toast = Some(Toast {
            text,
            kind: ToastKind::Error,
            until: self.clock + 20.0,
            action: can_add.then_some(ToastAction::AddRest),
        });
        if can_add {
            self.unfinished_playlists.push(list);
        }
    }

    /// The server accepted creating a playlist, but its response could not be read. Refresh
    /// the library instead of reopening a draft that would invite a duplicate create.
    pub(super) fn handle_playlist_create_uncertain(&mut self, title: &str, err: &Error) {
        self.note_session_error(err);
        let before = std::mem::replace(&mut self.startup.force_refresh, true);
        let on_playlists = self.page == super::Page::Library(super::LibTab::Playlists);
        self.library_changed();
        if !on_playlists {
            self.load_library_playlists();
        }
        self.startup.force_refresh = before;
        self.toast = Some(Toast {
            text: tr!("playlist.create_response_uncertain", title = title),
            kind: ToastKind::Error,
            until: self.clock + 20.0,
            action: None,
        });
    }

    /// For the button in the message.
    pub fn add_rest_of_last_playlist(&mut self) {
        if let Some(list) = self.unfinished_playlists.last() {
            self.add_rest_of_playlist(&list.id.clone());
        }
    }

    pub fn add_rest_of_playlist(&mut self, id: &str) {
        if !self.can_mutate_library_playlists() {
            return;
        }
        let Some(at) = self.unfinished_playlists.iter().position(|l| l.id == id) else {
            return;
        };
        if self.is_playlist_write_pending(id) {
            self.show_playlist_busy();
            return;
        }
        if self.offline_mode {
            let list = self.unfinished_playlists.remove(at);
            self.offer_rest(list, &Error::Other(tr!("playlist.offline_on").into()));
            return;
        }
        let Some(token) = self.begin_playlist_write(id) else {
            self.show_playlist_busy();
            return;
        };
        let list = self.unfinished_playlists.remove(at);
        self.show_info_toast(tr!("playlist.adding_rest", title = list.title));
        let wait = SETTLE.saturating_sub(list.failed_at.elapsed());
        if let Some(toast) = &mut self.toast {
            toast.until += wait.as_secs_f64();
        }
        let epoch = self.settings.epoch();
        let target = id.to_string();
        self.spawn(
            "wait for Apple Music",
            move |_| std::thread::sleep(wait),
            move |s, ()| {
                if !epoch.current() || !s.playlist_write_is_current(&target, token) {
                    return false;
                }
                if s.offline_mode {
                    if s.end_playlist_write(&target, token).is_none() {
                        return false;
                    }
                    s.offer_rest(list, &Error::Other(tr!("playlist.offline_on").into()));
                } else {
                    s.finish_playlist(list, token);
                }
                true
            },
        );
    }

    fn finish_playlist(&mut self, list: Unfinished, token: u64) {
        let before = list.confirmed.len();
        let (id, title) = (list.id.clone(), list.title.clone());
        let all: Vec<Track> = list.confirmed.iter().chain(&list.left).cloned().collect();
        let epoch = self.settings.epoch();
        let worker_epoch = epoch.clone();
        let id_done = id.clone();
        self.spawn(
            "add the rest of a playlist",
            move |be| finish(be, &worker_epoch, list),
            move |s, missing| {
                if !epoch.current() || !s.playlist_write_is_current(&id_done, token) {
                    return false;
                }
                let now = missing.as_ref().map_or(&all, |(list, _)| &list.confirmed);
                let mut added = now[before..].to_vec();
                // The user may have added some of them here in the meantime.
                if let Some(playlist) = s.playlists.get(&id_done).and_then(Load::ready) {
                    let mut listed = Copies::of(&playlist.tracks);
                    for track in &now[..before] {
                        listed.take(track);
                    }
                    added.retain(|track| !listed.take(track));
                }
                s.append_tracks(&id_done, &added);
                let Some(reload_after) = s.end_playlist_write(&id_done, token) else {
                    return false;
                };
                let epoch_before = s.settings.epoch();
                let mut reloaded = false;
                match missing {
                    Some((list, err)) => {
                        if matches!(err, Error::Conflict) && !s.offline_mode {
                            s.reload_playlist_from_server(&id_done);
                            reloaded = true;
                        }
                        s.offer_rest(list, &err);
                    }
                    None => {
                        s.show_toast(tr!("playlist.added_rest", title = title));
                        // The fresh server snapshot is authoritative; reload it so a different
                        // server-side order replaces the locally appended requested order.
                        if !s.offline_mode && (reload_after || s.playlists.contains_key(&id_done)) {
                            s.reload_playlist_from_server(&id_done);
                            reloaded = true;
                        }
                    }
                }
                if reload_after && !reloaded && epoch_before.current() {
                    s.reload_playlist_from_server(&id_done);
                }
                true
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn songs(range: std::ops::Range<usize>) -> Vec<Track> {
        range
            .map(|i| Track {
                id: format!("song-{i}"),
                ..Track::default()
            })
            .collect()
    }

    /// A playlist whose second request failed, though Apple took the first `arrived` songs.
    fn cut_off(be: &Backend, tracks: Vec<Track>, arrived: usize) -> Unfinished {
        let made = be
            .catalog
            .create_library_playlist("Long", None, &tracks[..arrived])
            .unwrap();
        Unfinished {
            id: made.id,
            title: made.title,
            confirmed: tracks[..BATCH].to_vec(),
            left: tracks[BATCH..].to_vec(),
            failed_at: Instant::now(),
        }
    }

    #[test]
    fn create_preserves_partial_playlist_and_reports_unconfirmed_tracks() {
        let be = Backend::mock();
        let epoch = AccountEpoch::default();
        let tracks = songs(0..3);
        let outcome = create(
            &be,
            &epoch,
            lyra_core::mock::CREATE_TRACKS_INCOMPLETE,
            None,
            &tracks,
        )
        .unwrap();
        let SaveOutcome::Created(playlist, Some((list, err))) = outcome else {
            panic!("expected created playlist with unconfirmed tracks");
        };
        assert_eq!(list.playlist_id(), playlist.id);
        assert!(playlist.tracks.is_empty());
        assert!(list.confirmed.is_empty());
        assert_eq!(list.left.len(), 3);
        assert!(matches!(err, Error::NotConfirmed));
        assert_eq!(
            be.catalog
                .library_playlists()
                .unwrap()
                .iter()
                .filter(|playlist| playlist.title == lyra_core::mock::CREATE_TRACKS_INCOMPLETE)
                .count(),
            1
        );
    }

    #[test]
    fn create_unreadable_response_is_uncertain_and_not_retried() {
        let be = Backend::mock();
        let epoch = AccountEpoch::default();
        let outcome = create(
            &be,
            &epoch,
            lyra_core::mock::CREATE_RESPONSE_UNREADABLE,
            None,
            &songs(0..2),
        )
        .unwrap();
        assert!(matches!(outcome, SaveOutcome::ResponseUncertain(_)));
        assert_eq!(
            be.catalog
                .library_playlists()
                .unwrap()
                .iter()
                .filter(|playlist| playlist.title == lyra_core::mock::CREATE_RESPONSE_UNREADABLE)
                .count(),
            1
        );
    }

    fn named(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            ..Track::default()
        }
    }

    fn created_incomplete(be: &Backend, tracks: &[Track]) -> Unfinished {
        let outcome = create(
            be,
            &AccountEpoch::default(),
            lyra_core::mock::CREATE_TRACKS_INCOMPLETE,
            None,
            tracks,
        )
        .unwrap();
        let SaveOutcome::Created(_, Some((list, _))) = outcome else {
            panic!("expected an incomplete created playlist");
        };
        list
    }

    fn track_ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.id.as_str()).collect()
    }

    #[test]
    fn created_incomplete_explicit_add_rest_recovers_empty_snapshot() {
        let be = Backend::mock();
        let wanted = songs(0..3);
        let list = created_incomplete(&be, &wanted);
        let id = list.id.clone();
        assert!(be.catalog.playlist(&id).unwrap().tracks.is_empty());
        // No automatic retry happened during creation; finishing explicitly appends all.
        assert!(finish(&be, &AccountEpoch::default(), list).is_none());
        assert_eq!(be.catalog.playlist(&id).unwrap().tracks, wanted);
    }

    #[test]
    fn created_incomplete_partial_snapshot_preserves_copies_and_adds_missing() {
        let be = Backend::mock();
        let wanted = vec![named("a"), named("a"), named("b")];
        let list = created_incomplete(&be, &wanted);
        let id = list.id.clone();
        be.catalog
            .add_playlist_tracks(&id, &[named("b"), named("a")])
            .unwrap();
        assert!(finish(&be, &AccountEpoch::default(), list).is_none());
        assert_eq!(
            track_ids(&be.catalog.playlist(&id).unwrap().tracks),
            ["b", "a", "a"]
        );

        // Already-complete duplicates are preserved without appending extra copies.
        let be = Backend::mock();
        let list = created_incomplete(&be, &wanted);
        let id = list.id.clone();
        be.catalog.add_playlist_tracks(&id, &wanted).unwrap();
        assert!(finish(&be, &AccountEpoch::default(), list).is_none());
        assert_eq!(
            track_ids(&be.catalog.playlist(&id).unwrap().tracks),
            ["a", "a", "b"]
        );
    }

    #[test]
    fn created_incomplete_conflicting_snapshots_are_not_appended() {
        // An unexpected server track means the playlist changed elsewhere.
        let be = Backend::mock();
        let wanted = songs(0..2);
        let list = created_incomplete(&be, &wanted);
        let id = list.id.clone();
        be.catalog
            .add_playlist_tracks(&id, &[named("extra")])
            .unwrap();
        let (list, err) = finish(&be, &AccountEpoch::default(), list).expect("still unfinished");
        assert!(matches!(err, Error::Conflict));
        assert_eq!(list.left.len(), 2);
        assert_eq!(
            track_ids(&be.catalog.playlist(&id).unwrap().tracks),
            ["extra"]
        );

        // More copies on the server than we requested is also a conflict.
        let be = Backend::mock();
        let wanted = vec![named("a")];
        let list = created_incomplete(&be, &wanted);
        let id = list.id.clone();
        be.catalog
            .add_playlist_tracks(&id, &[named("a"), named("a")])
            .unwrap();
        let (list, err) = finish(&be, &AccountEpoch::default(), list).expect("still unfinished");
        assert!(matches!(err, Error::Conflict));
        assert_eq!(list.left.len(), 1);
        assert_eq!(
            track_ids(&be.catalog.playlist(&id).unwrap().tracks),
            ["a", "a"]
        );
    }

    #[test]
    fn stale_or_missing_snapshots_do_not_append_rest() {
        let be = Backend::mock();
        let wanted = songs(0..2);
        let list = created_incomplete(&be, &wanted);
        let id = list.id.clone();
        be.catalog.delete_library_playlist(&id).unwrap();
        let (list, err) = finish(&be, &AccountEpoch::default(), list).expect("still unfinished");
        assert!(matches!(err, Error::NotFound));
        assert_eq!(list.left.len(), 2);

        // A batch whose confirmed tracks vanished from the fresh snapshot is conflicting too.
        let be = Backend::mock();
        let list = cut_off(&be, songs(0..100), 99);
        let id = list.id.clone();
        let (list, err) = finish(&be, &AccountEpoch::default(), list).expect("still unfinished");
        assert!(matches!(err, Error::Conflict));
        assert!(list.left.is_empty());
        assert_eq!(be.catalog.playlist(&id).unwrap().tracks.len(), 99);
    }

    #[test]
    fn offer_rest_explains_created_playlist_with_unconfirmed_tracks() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list =
            Unfinished::created_incomplete("p.mock-partial".into(), "New Mix".into(), songs(0..2));
        app.offer_rest(list, &Error::NotConfirmed);
        assert!(app.can_add_rest("p.mock-partial"));
        let toast = app.toast.as_ref().expect("partial create toast");
        assert!(toast.text.contains("Created") && toast.text.contains("New Mix"));
        assert_eq!(toast.action, Some(ToastAction::AddRest));
    }

    #[test]
    fn exactly_the_missing_songs_are_added() {
        // The failed request didn't arrive, did arrive, or one of its songs was added by hand.
        for arrived in [100, 200, 101] {
            let be = Backend::mock();
            let mut wanted = songs(0..250);
            // Kept twice on purpose.
            wanted[110] = wanted[10].clone();
            let list = cut_off(&be, wanted.clone(), arrived);
            let id = list.id.clone();
            assert!(finish(&be, &AccountEpoch::default(), list).is_none());
            assert_eq!(be.catalog.playlist(&id).unwrap().tracks, wanted);
        }
    }

    #[test]
    fn the_playlist_on_screen_matches_apple_and_its_menu_offers_the_rest() {
        let mut s = Lyra::new(Backend::mock(), super::super::Saved::default());
        s.sync = true;
        s.boot();
        let list = cut_off(&s.be, songs(0..250), 100);
        let id = list.id.clone();
        s.load_library_playlists();
        s.load_playlist(&id);
        s.offer_rest(list, &Error::NotFound);
        let other = cut_off(&s.be, songs(0..250), 100);
        let other_id = other.id.clone();
        s.offer_rest(other, &Error::NotFound);
        assert!(s.can_add_rest(&id));

        s.add_tracks_to_playlist(&id, songs(100..101));
        s.add_rest_of_playlist(&id);
        assert!(!s.can_add_rest(&id));
        assert!(s.can_add_rest(&other_id));
        let on_screen: Vec<&str> = s.playlists[&id]
            .ready()
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        let at_apple = s.be.catalog.playlist(&id).unwrap().tracks;
        assert_eq!(on_screen.len(), 250);
        assert!(at_apple.iter().map(|t| t.id.as_str()).eq(on_screen));
    }

    #[test]
    fn recovery_refreshes_the_displayed_playlist_from_the_authoritative_server_order() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let wanted = vec![named("a"), named("a"), named("b")];
        let list = created_incomplete(&app.be, &wanted);
        let id = list.id.clone();
        // Apple already has b before a, unlike the requested order.
        app.be
            .catalog
            .add_playlist_tracks(&id, &[named("b"), named("a")])
            .unwrap();
        // The create response's playlist is on screen with no tracks yet.
        let mut displayed = app.be.catalog.playlist(&id).unwrap();
        displayed.tracks.clear();
        app.playlists.insert(id.clone(), Load::Ready(displayed));
        app.offer_rest(list, &Error::NotConfirmed);
        app.add_rest_of_playlist(&id);

        let server = app.be.catalog.playlist(&id).unwrap();
        let at_apple = track_ids(&server.tracks);
        assert_eq!(at_apple, ["b", "a", "a"]);
        let on_screen = track_ids(&app.playlists[&id].ready().unwrap().tracks);
        assert_eq!(
            on_screen, at_apple,
            "recovery must show Apple's actual order, not the requested append order"
        );
    }

    #[test]
    fn sign_out_discards_pending_add_rest_and_its_action() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        app.offer_rest(list, &Error::NotFound);
        assert!(app.can_add_rest(&id));
        app.sign_out();
        assert!(!app.can_add_rest(&id));
        assert!(
            !app.toast
                .as_ref()
                .is_some_and(|t| t.action == Some(ToastAction::AddRest))
        );
    }

    #[test]
    fn a_session_that_ends_while_saving_still_says_what_is_missing() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        app.settings.account = super::super::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        app.offer_rest(list, &Error::SessionExpired);
        let toast = app.toast.as_ref().expect("the playlist is incomplete");
        assert!(toast.text.contains("100 of 250"), "{}", toast.text);
        assert_eq!(toast.action, None);
        assert!(!app.can_add_rest(&id));
    }

    #[test]
    fn sign_out_during_settle_does_not_add_tracks_or_restore_action() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        app.offer_rest(list, &Error::NotFound);
        app.defer_spawns = true;
        app.add_rest_of_playlist(&id);
        let wait = app.deferred_spawns.remove(0);
        app.sign_out();
        let outstanding = app.deferred_spawns.len();
        wait(&mut app);
        assert_eq!(app.deferred_spawns.len(), outstanding);
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 100);
        assert!(!app.can_add_rest(&id));
    }

    #[test]
    fn old_epoch_refuses_remote_playlist_requests() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        let epoch = app.settings.epoch();
        app.sign_out();
        assert!(matches!(
            finish(&app.be, &epoch, list),
            Some((_, Error::Unauthorized))
        ));
        assert!(matches!(
            create(&app.be, &epoch, "Old account", None, &songs(0..250)),
            Err(Error::Unauthorized)
        ));
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 100);
    }

    #[test]
    fn stale_finish_result_does_not_restore_state_on_new_account() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let mut tracks = songs(0..250);
        tracks[220].id = "fail-track".into();
        let list = cut_off(&app.be, tracks, 100);
        let id = list.id.clone();
        app.defer_spawns = true;
        let token = app.begin_playlist_write(&id).expect("write token");
        app.finish_playlist(list, token);
        let callback = app.deferred_spawns.remove(0);
        app.sign_out();
        let toast_before = app.toast.clone();
        callback(&mut app);
        assert!(!app.can_add_rest(&id));
        assert_eq!(app.toast, toast_before);
    }

    #[test]
    fn account_transition_discards_duplicate_save_modal_without_waiting_for_reload() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        app.open_library_duplicates();
        app.duplicates.as_mut().unwrap().busy = true;
        app.export_busy = true;
        // Deliver no callbacks from the linking job yet; there may be no reload
        // if linking fails. Neither stale saving indicator should survive.
        app.defer_spawns = true;
        app.link_drm_account();
        assert!(app.duplicates.is_none());
        assert!(!app.export_busy);
    }

    #[test]
    fn stale_create_callbacks_are_not_applied() {
        for failed in [false, true] {
            let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
            app.sync = true;
            app.boot();
            app.defer_spawns = true;
            app.spawn_playlist_create(
                "create playlist test",
                "create failed",
                move |_, _| if failed { Err(Error::NotFound) } else { Ok(()) },
                |_, ()| panic!("stale success callback"),
                |_| panic!("stale failure callback"),
            );
            let callback = app.deferred_spawns.remove(0);
            app.sign_out();
            callback(&mut app);
        }
    }

    #[test]
    fn a_rest_that_fails_again_keeps_what_is_left() {
        let be = Backend::mock();
        let mut tracks = songs(0..250);
        tracks[220].id = "fail-track".into();
        let (list, _) = finish(&be, &AccountEpoch::default(), cut_off(&be, tracks, 100)).unwrap();
        assert_eq!(list.left.len(), 50);

        // Apple doesn't show the new playlist yet, so nothing can be told about it.
        let mut unseen = cut_off(&be, songs(0..250), 100);
        unseen.id = "p.not-yet".into();
        let (list, _) = finish(&be, &AccountEpoch::default(), unseen).unwrap();
        assert_eq!(list.left.len(), 150);
    }

    #[test]
    fn add_rest_serializes_wait_verification_and_append_under_write_token() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        app.load_library_playlists();
        app.load_playlist(&id);
        app.go(super::super::Page::Playlist(id.clone()));
        app.offer_rest(list, &Error::NotFound);
        assert!(app.can_add_rest(&id));

        app.defer_spawns = true;
        app.add_rest_of_playlist(&id);
        assert!(
            app.is_playlist_write_pending(&id),
            "Add Rest holds the playlist write token while waiting"
        );
        assert!(!app.can_add_rest(&id));
        assert_eq!(app.deferred_spawns.len(), 1);
        let wait = app.deferred_spawns.remove(0);

        // Another mutation cannot overlap while Add Rest waits for Apple to settle.
        app.add_tracks_to_playlist(&id, vec![named("blocked")]);
        app.move_playlist_track(&id, 0, 1);
        assert!(app.deferred_spawns.is_empty());
        assert!(app.is_playlist_write_pending(&id));
        assert_eq!(app.playlists[&id].ready().unwrap().tracks.len(), 100);
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 100);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("still being saved"))
        );

        // Verification and append remain under the same token after the wait finishes.
        wait(&mut app);
        assert!(app.is_playlist_write_pending(&id));
        assert_eq!(app.deferred_spawns.len(), 1);
        let finish = app.deferred_spawns.remove(0);
        app.add_tracks_to_playlist(&id, vec![named("blocked")]);
        assert!(app.deferred_spawns.is_empty());
        assert!(app.is_playlist_write_pending(&id));

        app.defer_spawns = false;
        finish(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        let server = app.be.catalog.playlist(&id).unwrap();
        assert_eq!(server.tracks.len(), 250);
        let on_screen = track_ids(&app.playlists[&id].ready().unwrap().tracks);
        assert_eq!(on_screen.len(), 250);
        assert_eq!(on_screen, track_ids(&server.tracks));
    }

    #[test]
    fn add_rest_contention_keeps_unfinished_recovery_for_retry() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        app.load_library_playlists();
        app.load_playlist(&id);
        app.go(super::super::Page::Playlist(id.clone()));
        app.offer_rest(list, &Error::NotFound);
        assert!(app.can_add_rest(&id));

        app.defer_spawns = true;
        app.move_playlist_track(&id, 0, 1);
        assert!(app.is_playlist_write_pending(&id));
        let rewrite = app.deferred_spawns.remove(0);

        app.add_rest_of_playlist(&id);
        assert!(
            app.deferred_spawns.is_empty(),
            "Add Rest waits for the active playlist write"
        );
        assert!(app.can_add_rest(&id), "unfinished recovery stays available");
        assert!(app.is_playlist_write_pending(&id));
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 100);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("still being saved"))
        );

        app.defer_spawns = false;
        rewrite(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        assert!(app.can_add_rest(&id));
        app.add_rest_of_playlist(&id);
        assert!(!app.is_playlist_write_pending(&id));
        assert!(!app.can_add_rest(&id));
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 250);
        assert_eq!(app.playlists[&id].ready().unwrap().tracks.len(), 250);
    }

    #[test]
    fn refresh_during_add_rest_defers_reload_and_preserves_conflict_recovery() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let wanted = vec![named("a"), named("b")];
        let list = created_incomplete(&app.be, &wanted);
        let id = list.id.clone();
        let mut displayed = app.be.catalog.playlist(&id).unwrap();
        displayed.tracks.clear();
        app.playlists.insert(id.clone(), Load::Ready(displayed));
        app.go(super::super::Page::Playlist(id.clone()));
        app.offer_rest(list, &Error::NotConfirmed);

        app.defer_spawns = true;
        app.add_rest_of_playlist(&id);
        assert!(app.is_playlist_write_pending(&id));
        let wait = app.deferred_spawns.remove(0);
        app.be
            .catalog
            .add_playlist_tracks(&id, &[named("other")])
            .unwrap();

        app.defer_spawns = false;
        app.refresh();
        assert!(app.is_playlist_write_pending(&id));
        assert!(app.playlists[&id].ready().unwrap().tracks.is_empty());

        wait(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        assert!(app.can_add_rest(&id), "conflicting rest stays recoverable");
        assert_eq!(
            track_ids(&app.playlists[&id].ready().unwrap().tracks),
            ["other"]
        );
        assert_eq!(
            track_ids(&app.be.catalog.playlist(&id).unwrap().tracks),
            ["other"]
        );
    }

    #[test]
    fn signed_out_or_relinking_rejects_add_rest_and_create() {
        let mut app = Lyra::new(Backend::mock(), super::super::Saved::default());
        app.sync = true;
        app.boot();
        let list = cut_off(&app.be, songs(0..250), 100);
        let id = list.id.clone();
        app.offer_rest(list, &Error::NotFound);
        assert!(app.can_add_rest(&id));

        app.defer_spawns = true;
        app.be.mock = false;
        app.settings.account = super::super::AccountUi::SignedOut;
        app.settings.creds = lyra_core::Credentials::default();
        assert!(!app.can_add_rest(&id));
        app.add_rest_of_playlist(&id);
        assert!(app.deferred_spawns.is_empty());
        assert!(!app.is_playlist_write_pending(&id));
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 100);

        app.settings.creds = lyra_core::Credentials {
            developer_token: "dev".into(),
            media_user_token: "old".into(),
            storefront: "us".into(),
        };
        app.settings.account = super::super::AccountUi::Linking;
        assert!(!app.can_add_rest(&id));
        app.add_rest_of_playlist(&id);
        assert!(app.deferred_spawns.is_empty());
        assert!(!app.is_playlist_write_pending(&id));
        assert_eq!(app.be.catalog.playlist(&id).unwrap().tracks.len(), 100);

        app.spawn_playlist_create(
            "create playlist test",
            "create failed",
            move |_, _| -> lyra_core::Result<()> {
                panic!("must not run without a settled account")
            },
            |_, ()| panic!("stale success callback"),
            |_| {},
        );
        assert!(app.deferred_spawns.is_empty());
    }
}
