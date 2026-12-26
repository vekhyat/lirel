//! Saving a long list of songs as one Apple Music playlist.
//!
//! Apple takes 100 songs a request and has no request to delete a playlist. When one in the
//! middle fails, the playlist stays with the first songs, and Lyra offers to add the rest.

use std::collections::HashSet;

use lyra_core::{Error, Playlist, Track};

use super::{Lyra, Toast, ToastAction, ToastKind};
use crate::backend::Backend;

const BATCH: usize = 100;

/// A playlist that Apple Music may have only in part.
#[derive(Clone, Debug)]
pub struct Unfinished {
    id: String,
    title: String,
    tracks: Vec<Track>,
    /// How many of `tracks` Apple said it took. The request for the next batch failed, which
    /// can also happen after Apple took it.
    confirmed: usize,
}

type Missing = Option<(Unfinished, Error)>;

/// Creates a library playlist with all of `tracks`, or with the first ones and what is missing.
pub(super) fn create(
    be: &Backend,
    name: &str,
    description: Option<&str>,
    tracks: &[Track],
) -> lyra_core::Result<(Playlist, Missing)> {
    let confirmed = tracks.len().min(BATCH);
    let mut created =
        be.catalog
            .create_library_playlist(name, description, &tracks[..confirmed])?;
    if created.id.trim().is_empty() {
        return Err(Error::Other("missing playlist id".into()));
    }
    if tracks.len() == confirmed {
        return Ok((created, None));
    }
    let missing = add_rest(
        be,
        Unfinished {
            id: created.id.clone(),
            title: name.into(),
            tracks: tracks.to_vec(),
            confirmed,
        },
    );
    let have = missing.as_ref().map_or(tracks.len(), |(u, _)| u.confirmed);
    created.tracks = tracks[..have].to_vec();
    Ok((created, missing))
}

fn add_rest(be: &Backend, mut list: Unfinished) -> Missing {
    while list.confirmed < list.tracks.len() {
        let batch = list.next_batch();
        let len = batch.len();
        if let Err(err) = be.catalog.add_playlist_tracks(&list.id, batch) {
            log::warn!(
                "Apple Music confirmed {} of {} songs in a playlist: {err}",
                list.confirmed,
                list.tracks.len()
            );
            return Some((list, err));
        }
        list.confirmed += len;
    }
    None
}

/// Looks at what Apple has first, so songs from a request that did arrive aren't added twice.
fn finish(be: &Backend, mut list: Unfinished) -> Missing {
    let have = match be.catalog.playlist(&list.id) {
        Ok(playlist) => playlist.tracks,
        Err(err) => return Some((list, err)),
    };
    let have_ids: HashSet<&str> = have.iter().flat_map(ids).collect();
    let taken = &list.tracks[..list.confirmed];
    let last = &taken[taken.len().saturating_sub(BATCH)..];
    if !last.iter().flat_map(ids).any(|id| have_ids.contains(id)) {
        let err = Error::Other("it is still saving the first songs, try again in a moment".into());
        return Some((list, err));
    }
    let taken_ids: HashSet<&str> = taken.iter().flat_map(ids).collect();
    let mut new_ids = (list.next_batch().iter().flat_map(ids))
        .filter(|id| !taken_ids.contains(id))
        .peekable();
    let arrived = match new_ids.peek() {
        Some(_) => new_ids.any(|id| have_ids.contains(id)),
        // Only songs that are in there already: another copy of them makes it longer.
        None => have.len() > list.confirmed,
    };
    drop(new_ids);
    if arrived {
        list.confirmed += list.next_batch().len();
    }
    add_rest(be, list)
}

impl Unfinished {
    fn next_batch(&self) -> &[Track] {
        let end = self.tracks.len().min(self.confirmed + BATCH);
        &self.tracks[self.confirmed..end]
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
    /// Says that a playlist is incomplete, with a button that adds the rest.
    pub(super) fn offer_rest(&mut self, list: Unfinished, err: &Error) {
        self.note_session_error(err);
        self.toast = Some(Toast {
            text: format!(
                "Apple Music confirmed only {} of {} songs in \u{201c}{}\u{201d}.",
                list.confirmed,
                list.tracks.len(),
                list.title
            ),
            kind: ToastKind::Error,
            until: self.clock + 20.0,
            action: Some(ToastAction::AddRest),
        });
        self.unfinished_playlist = Some(list);
    }

    pub fn add_rest_of_playlist(&mut self) {
        if self.offline_mode {
            self.show_error_toast("Turn off Offline Mode to edit playlists.");
            return;
        }
        let Some(list) = self.unfinished_playlist.take() else {
            return;
        };
        self.show_info_toast(format!(
            "Adding the rest to \u{201c}{}\u{201d}\u{2026}",
            list.title
        ));
        let before = list.clone();
        self.spawn(
            "add the rest of a playlist",
            move |be| finish(be, list),
            move |s, missing| {
                let total = before.tracks.len();
                let now = missing.as_ref().map_or(total, |(list, _)| list.confirmed);
                s.append_tracks(&before.id, &before.tracks[before.confirmed..now]);
                match missing {
                    Some((list, err)) => s.offer_rest(list, &err),
                    None => s.show_toast(format!(
                        "All {total} songs are in \u{201c}{}\u{201d}",
                        before.title
                    )),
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

    /// A playlist whose second request failed, and that Apple has `arrived` songs of.
    fn cut_off(be: &Backend, tracks: Vec<Track>, arrived: usize) -> Unfinished {
        let made = be
            .catalog
            .create_library_playlist("Long", None, &tracks[..arrived])
            .unwrap();
        Unfinished {
            id: made.id,
            title: made.title,
            tracks,
            confirmed: BATCH,
        }
    }

    #[test]
    fn the_rest_is_added_once_whether_or_not_the_failed_request_arrived() {
        for arrived in [100, 200] {
            let be = Backend::mock();
            let list = cut_off(&be, songs(0..250), arrived);
            let id = list.id.clone();
            assert!(finish(&be, list).is_none());
            assert_eq!(be.catalog.playlist(&id).unwrap().tracks, songs(0..250));
        }
    }

    #[test]
    fn a_rest_that_fails_again_keeps_its_place() {
        let be = Backend::mock();
        let mut tracks = songs(0..250);
        tracks[220].id = "fail-track".into();
        let (list, _) = finish(&be, cut_off(&be, tracks, 100)).unwrap();
        assert_eq!(list.confirmed, 200);

        // Apple doesn't show the new playlist yet, so nothing can be told about it.
        let mut unseen = cut_off(&be, songs(0..250), 100);
        unseen.id = "p.not-yet".into();
        let (list, _) = finish(&be, unseen).unwrap();
        assert_eq!(list.confirmed, 100);
    }
}
