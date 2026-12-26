//! Saving a long list of songs as one Apple Music playlist.
//!
//! Apple takes 100 songs a request and has no request to delete a playlist. When one in the
//! middle fails, the playlist stays with the first songs, and Lyra offers to add the rest.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use lyra_core::{Error, Playlist, Track};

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
    total: usize,
    /// The songs Apple hasn't confirmed, in order.
    left: Vec<Track>,
    failed_at: Instant,
}

type Missing = Option<(Unfinished, Error)>;

/// Creates a library playlist with all of `tracks`, or with the first ones and what is missing.
pub(super) fn create(
    be: &Backend,
    name: &str,
    description: Option<&str>,
    tracks: &[Track],
) -> lyra_core::Result<(Playlist, Missing)> {
    let (first, left) = tracks.split_at(tracks.len().min(BATCH));
    let mut created = be
        .catalog
        .create_library_playlist(name, description, first)?;
    if created.id.trim().is_empty() {
        return Err(Error::Other("missing playlist id".into()));
    }
    if left.is_empty() {
        return Ok((created, None));
    }
    let missing = add(
        be,
        Unfinished {
            id: created.id.clone(),
            title: name.into(),
            total: tracks.len(),
            left: left.to_vec(),
            failed_at: Instant::now(),
        },
    );
    let left = missing.as_ref().map_or(0, |(list, _)| list.left.len());
    created.tracks = tracks[..tracks.len() - left].to_vec();
    Ok((created, missing))
}

fn add(be: &Backend, mut list: Unfinished) -> Missing {
    while !list.left.is_empty() {
        let next = list.left.len().min(BATCH);
        if let Err(err) = be.catalog.add_playlist_tracks(&list.id, &list.left[..next]) {
            log::warn!(
                "{} of {} songs in a playlist not confirmed: {err}",
                list.left.len(),
                list.total
            );
            list.failed_at = Instant::now();
            return Some((list, err));
        }
        list.left.drain(..next);
    }
    None
}

/// Adds the songs that the playlist doesn't show.
fn finish(be: &Backend, mut list: Unfinished) -> Missing {
    std::thread::sleep(SETTLE.saturating_sub(list.failed_at.elapsed()));
    let shown = match be.catalog.playlist(&list.id) {
        Ok(playlist) => playlist.tracks,
        Err(err) => return Some((list, err)),
    };
    if shown.is_empty() {
        let err = Error::Other("It is still being saved. Try again in a moment.".into());
        return Some((list, err));
    }
    remove_shown(&mut list.left, &shown);
    add(be, list)
}

fn remove_shown(tracks: &mut Vec<Track>, shown: &[Track]) {
    let shown: HashSet<&str> = shown.iter().flat_map(ids).collect();
    tracks.retain(|track| !ids(track).any(|id| shown.contains(id)));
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
    /// Says that a playlist is incomplete and why, with a button that adds the rest.
    pub(super) fn offer_rest(&mut self, list: Unfinished, err: &Error) {
        self.note_session_error(err);
        self.toast = Some(Toast {
            text: format!(
                "Apple Music confirmed only {} of {} songs in \u{201c}{}\u{201d}: {err}",
                list.total - list.left.len(),
                list.total,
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
        if let Some(toast) = &mut self.toast {
            toast.until += SETTLE.as_secs_f64();
        }
        let before = list.clone();
        self.spawn(
            "add the rest of a playlist",
            move |be| finish(be, list),
            move |s, missing| {
                let mut added = before.left;
                if let Some((list, _)) = &missing {
                    remove_shown(&mut added, &list.left);
                }
                if let Some(playlist) = s.playlists.get(&before.id).and_then(Load::ready) {
                    remove_shown(&mut added, &playlist.tracks);
                }
                s.append_tracks(&before.id, &added);
                match missing {
                    Some((list, err)) => s.offer_rest(list, &err),
                    None => s.show_toast(format!(
                        "Added the rest to \u{201c}{}\u{201d}",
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

    /// A playlist whose second request failed, though Apple took the first `arrived` songs.
    fn cut_off(be: &Backend, tracks: Vec<Track>, arrived: usize) -> Unfinished {
        let made = be
            .catalog
            .create_library_playlist("Long", None, &tracks[..arrived])
            .unwrap();
        Unfinished {
            id: made.id,
            title: made.title,
            total: tracks.len(),
            left: tracks[BATCH..].to_vec(),
            failed_at: Instant::now(),
        }
    }

    #[test]
    fn exactly_the_missing_songs_are_added() {
        // The failed request didn't arrive, did arrive, or one of its songs was added by hand.
        for arrived in [100, 200, 101] {
            let be = Backend::mock();
            let list = cut_off(&be, songs(0..250), arrived);
            let id = list.id.clone();
            assert!(finish(&be, list).is_none());
            assert_eq!(be.catalog.playlist(&id).unwrap().tracks, songs(0..250));
        }
    }

    #[test]
    fn a_rest_that_fails_again_keeps_what_is_left() {
        let be = Backend::mock();
        let mut tracks = songs(0..250);
        tracks[220].id = "fail-track".into();
        let (list, _) = finish(&be, cut_off(&be, tracks, 100)).unwrap();
        assert_eq!(list.left.len(), 50);

        // Apple doesn't show the new playlist yet, so nothing can be told about it.
        let mut unseen = cut_off(&be, songs(0..250), 100);
        unseen.id = "p.not-yet".into();
        let (list, _) = finish(&be, unseen).unwrap();
        assert_eq!(list.left.len(), 150);
    }
}
