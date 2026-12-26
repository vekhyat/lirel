//! Saving a long list of songs as one Apple Music playlist.
//!
//! Apple takes 100 songs a request and has no request to delete a playlist. When one in the
//! middle fails, the playlist stays with the first songs, and Lyra offers to add the rest.

use std::collections::HashMap;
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
    confirmed: Vec<Track>,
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
            confirmed: first.to_vec(),
            left: left.to_vec(),
            failed_at: Instant::now(),
        },
    );
    created.tracks = match &missing {
        Some((list, _)) => list.confirmed.clone(),
        None => tracks.to_vec(),
    };
    Ok((created, missing))
}

fn add(be: &Backend, mut list: Unfinished) -> Missing {
    while !list.left.is_empty() {
        let next = list.left.len().min(BATCH);
        if let Err(err) = be.catalog.add_playlist_tracks(&list.id, &list.left[..next]) {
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

/// Adds the songs that the playlist doesn't show. Call it `SETTLE` after the failure.
fn finish(be: &Backend, mut list: Unfinished) -> Missing {
    let shown = match be.catalog.playlist(&list.id) {
        Ok(playlist) => playlist.tracks,
        Err(err) => return Some((list, err)),
    };
    if shown.is_empty() {
        let err = Error::Other("It is still being saved. Try again in a moment.".into());
        return Some((list, err));
    }
    let mut arrived = Copies::of(&shown);
    // A song can be in the list twice: the confirmed copy is one of those shown.
    for track in &list.confirmed {
        arrived.take(track);
    }
    let (arrived, left) = list.left.into_iter().partition(|t| arrived.take(t));
    list.left = left;
    list.confirmed.extend::<Vec<Track>>(arrived);
    add(be, list)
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
    /// Whether songs are missing in this playlist. Its menu offers to add them, also after the
    /// message is gone.
    pub fn can_add_rest(&self, id: &str) -> bool {
        self.unfinished_playlists.iter().any(|list| list.id == id)
    }

    /// Says that a playlist is incomplete and why, with a button that adds the rest.
    pub(super) fn offer_rest(&mut self, list: Unfinished, err: &Error) {
        self.note_session_error(err);
        self.toast = Some(Toast {
            text: format!(
                "Apple Music confirmed only {} of {} songs in \u{201c}{}\u{201d}: {err}",
                list.confirmed.len(),
                list.confirmed.len() + list.left.len(),
                list.title
            ),
            kind: ToastKind::Error,
            until: self.clock + 20.0,
            action: Some(ToastAction::AddRest),
        });
        self.unfinished_playlists.push(list);
    }

    /// For the button in the message.
    pub fn add_rest_of_last_playlist(&mut self) {
        if let Some(list) = self.unfinished_playlists.last() {
            self.add_rest_of_playlist(&list.id.clone());
        }
    }

    pub fn add_rest_of_playlist(&mut self, id: &str) {
        let Some(at) = self.unfinished_playlists.iter().position(|l| l.id == id) else {
            return;
        };
        let list = self.unfinished_playlists.remove(at);
        if self.offline_mode {
            self.offer_rest(list, &Error::Other("Offline Mode is on".into()));
            return;
        }
        self.show_info_toast(format!(
            "Adding the rest to \u{201c}{}\u{201d}\u{2026}",
            list.title
        ));
        let wait = SETTLE.saturating_sub(list.failed_at.elapsed());
        if let Some(toast) = &mut self.toast {
            toast.until += wait.as_secs_f64();
        }
        self.spawn(
            "wait for Apple Music",
            move |_| std::thread::sleep(wait),
            move |s, ()| {
                if s.offline_mode {
                    s.offer_rest(list, &Error::Other("Offline Mode is on".into()));
                } else {
                    s.finish_playlist(list);
                }
                true
            },
        );
    }

    fn finish_playlist(&mut self, list: Unfinished) {
        let before = list.confirmed.len();
        let (id, title) = (list.id.clone(), list.title.clone());
        let all: Vec<Track> = list.confirmed.iter().chain(&list.left).cloned().collect();
        self.spawn(
            "add the rest of a playlist",
            move |be| finish(be, list),
            move |s, missing| {
                let now = missing.as_ref().map_or(&all, |(list, _)| &list.confirmed);
                let mut added = now[before..].to_vec();
                // The user may have added some of them here in the meantime.
                if let Some(playlist) = s.playlists.get(&id).and_then(Load::ready) {
                    let mut listed = Copies::of(&playlist.tracks);
                    for track in &now[..before] {
                        listed.take(track);
                    }
                    added.retain(|track| !listed.take(track));
                }
                s.append_tracks(&id, &added);
                match missing {
                    Some((list, err)) => s.offer_rest(list, &err),
                    None => s.show_toast(format!("Added the rest to \u{201c}{title}\u{201d}")),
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
    fn exactly_the_missing_songs_are_added() {
        // The failed request didn't arrive, did arrive, or one of its songs was added by hand.
        for arrived in [100, 200, 101] {
            let be = Backend::mock();
            let mut wanted = songs(0..250);
            // Kept twice on purpose.
            wanted[110] = wanted[10].clone();
            let list = cut_off(&be, wanted.clone(), arrived);
            let id = list.id.clone();
            assert!(finish(&be, list).is_none());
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
