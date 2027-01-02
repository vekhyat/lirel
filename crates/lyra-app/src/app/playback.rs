//! Playback transport, queue controls, status polling, and frame ticks.

use std::time::Duration;

use lyra_core::play::EndReason;
use lyra_core::{Failure, Item, PlayerState, PlayerStatus, StreamQuality, Track};
use rune::Tx;

use super::{LibTab, Load, Lyra, Page, Panel, PendingPlay};
use crate::queue::{QueueEdit, Repeat, Start};
use crate::ui::menu::MenuTarget;

/// Status polls that fail in a row before the transport is shown as stopped.
const STATUS_FAILURES: u8 = 3;
/// How far a song gets, in milliseconds, before it counts as playing.
const PROGRESS_MS: f64 = 10_000.0;

/// Who starts a song.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlayedBy {
    User,
    /// Lyra goes on by itself, so bit-perfect sound stays on the output it plays on.
    Queue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransitionOutcome {
    None,
    Accepted,
    Replaced,
}

// Headless runs can return from Rune without an interactive quit. The normal
// quit hook already took the history, so this cannot wait on the worker twice.
impl Drop for Lyra {
    fn drop(&mut self) {
        self.close_history();
    }
}

impl Lyra {
    pub fn toggle_listening_history(&mut self) {
        self.listening_history = !self.listening_history;
        self.configure_history();
        self.save_soon();
    }

    pub(super) fn configure_history(&mut self) {
        // First, so that Offline Mode sends nothing that waits from before.
        self.hold_history();
        #[cfg(feature = "real")]
        if let Some(history) = &mut self.history {
            if !self.lastfm.is_active() {
                self.play_tracker = Default::default();
            }
            history.configure(self.listening_history, &self.settings.creds);
            // A persisted opt-out is still the user's request to discard the queue.
            // Signing out with history enabled is not the same as opting out.
            if !self.listening_history {
                history.forget();
            }
        }
    }

    /// In Offline Mode, plays wait for Apple Music like they do without a connection.
    pub(super) fn hold_history(&self) {
        #[cfg(feature = "real")]
        if let Some(history) = &self.history {
            history.hold(self.offline_mode);
        }
    }

    pub(super) fn persist_play_stats(&mut self) {
        if self.sync {
            return;
        }
        if let Some(file) = self.play_stats.queue_save() {
            super::write_queued("save play stats", file);
        }
    }

    pub(super) fn flush_play_stats(&mut self) {
        if !self.sync {
            self.play_stats.flush();
        }
    }

    pub(crate) fn close_history(&mut self) {
        #[cfg(feature = "real")]
        lyra_player::sound::stop();
        self.flush_prefs();
        self.flush_recommender();
        self.flush_play_stats();
        self.flush_hidden_duplicates();
        self.finish_history(EndReason::Exit);
        #[cfg(feature = "real")]
        if let Some(history) = self.history.take() {
            history.close();
        }
    }

    pub(super) fn finish_history(&mut self, reason: EndReason) {
        let event = self.play_tracker.finish(reason);
        #[cfg(feature = "real")]
        if let Some(history) = &mut self.history {
            history.finish(event);
        }
        #[cfg(not(feature = "real"))]
        let _ = event;
    }

    pub(super) fn wants_history_sink(&self) -> bool {
        self.listening_history && self.settings.creds.signed_in()
    }

    pub(super) fn tick_play_sinks(&mut self, st: &PlayerStatus) -> bool {
        self.tick_play_sinks_inner(st, None)
    }

    #[cfg(test)]
    pub(crate) fn tick_play_sinks_at(
        &mut self,
        st: &PlayerStatus,
        now: std::time::Instant,
        at_ms: u64,
    ) -> bool {
        self.tick_play_sinks_inner(st, Some((now, at_ms)))
    }

    fn tick_play_sinks_inner(
        &mut self,
        st: &PlayerStatus,
        timing: Option<(std::time::Instant, u64)>,
    ) -> bool {
        let Some(track) = self.now.as_ref() else {
            return false;
        };
        let want_history = self.wants_history_sink();
        let want_scrobble = self.lastfm.is_active();
        let queued_before = self
            .lastfm
            .scrobbler
            .as_ref()
            .map_or(0, lyra_scrobble::Scrobbler::queued_count);
        let stats_rev_before = self.play_stats.revision();
        let mut sinks: Vec<&mut dyn lyra_core::play::PlaySink> = Vec::with_capacity(3);
        sinks.push(&mut self.play_stats);
        #[cfg(feature = "real")]
        if want_history && let Some(history) = self.history.as_mut() {
            sinks.push(history);
        }
        #[cfg(not(feature = "real"))]
        let _ = want_history;
        if want_scrobble && let Some(scrobbler) = self.lastfm.scrobbler.as_mut() {
            sinks.push(scrobbler);
        }
        dispatch_play_sinks_slice(&mut self.play_tracker, track, st, timing, &mut sinks);
        let mut changed = false;
        if self.play_stats.revision() != stats_rev_before {
            self.persist_play_stats();
            changed = true;
        }
        if want_scrobble {
            let queued_after = self
                .lastfm
                .scrobbler
                .as_ref()
                .map_or(0, lyra_scrobble::Scrobbler::queued_count);
            changed |= queued_after != self.lastfm.queued_count;
            self.lastfm.queued_count = queued_after;
            if queued_after > queued_before {
                self.lastfm_flush(false);
            }
        }
        changed
    }

    // ── Playback ────────────────────────────────────────────────────────────

    pub fn play_tracks(&mut self, tracks: Vec<Track>, start: Start) {
        self.pending_play = None;
        let prev = (self.status.state != PlayerState::Ended)
            .then(|| {
                self.now
                    .clone()
                    .map(|tr| (tr, self.progress.position_ms(self.clock).max(0.0) as u64))
            })
            .flatten();
        if !self.queue.set(tracks, start) {
            self.show_error_toast(tr!("toast.no_playable"));
            return;
        }
        if let Some((prev_track, listened_ms)) = prev
            && listened_ms >= 3_000
        {
            self.note_playback_outcome(&prev_track, listened_ms, true);
        }
        self.note_search_in_use();
        self.station_notice = None;
        self.reset_recommendations();
        self.start_chosen(EndReason::SkipForward);
    }

    /// Opens an explicit, validated Apple Music video link in the browser: Lyra has no
    /// player for videos. What plays goes on.
    pub fn open_video(&mut self, video: &Track) {
        let storefront = self.settings.creds.storefront.as_str();
        self.open_link = video
            .is_music_video
            .then(|| crate::share::music_video_link(storefront, &video.id, &video.title))
            .flatten()
            .filter(|url| crate::links::validate_music_video_url(url).is_ok());
        self.show_info_toast(if self.open_link.is_some() {
            tr!("toast.video_opening")
        } else {
            tr!("toast.video_unsupported")
        });
    }

    /// Consumes the queued browser action after re-validating it on the final open path.
    /// A tampered or non-Apple URL never reaches the OS opener.
    pub(crate) fn drain_open_link(&mut self) -> Option<String> {
        let link = self.open_link.take()?;
        if crate::share::validate_music_video_external_url(&link).is_ok() {
            Some(link)
        } else {
            self.show_error_toast(tr!("toast.video_unsupported"));
            None
        }
    }

    /// Plays an album, loading it first when its tracks are not here yet (a card's play
    /// button or context menu on a shelf the user has not opened).
    pub fn play_album(&mut self, id: &str, start: Start) {
        let id = id.trim();
        if !super::is_openable_album_id(id) {
            return;
        }
        self.queue_seq += 1;
        let complete = self.album_tracks_complete(id);
        if complete && let Some(a) = self.albums.get(id).and_then(Load::ready) {
            let tracks = a.tracks.clone();
            self.play_tracks(tracks, start);
            return;
        }
        self.pending_play = Some(PendingPlay::Album {
            id: id.to_string(),
            start,
        });
        self.load_album(id);
        self.resume_pending_play();
    }

    /// Plays a playlist, loading it first when its tracks are not here yet.
    pub fn play_playlist(&mut self, id: &str, start: Start) {
        self.queue_seq += 1;
        if let Some(p) = self.playlists.get(id).and_then(Load::ready) {
            let tracks = p.tracks.clone();
            self.play_tracks(tracks, start);
            return;
        }
        self.pending_play = Some(PendingPlay::Playlist {
            id: id.to_string(),
            start,
        });
        self.load_playlist(id);
        self.resume_pending_play();
    }

    /// Plays an artist's top songs directly from cached state so UI buttons avoid per-frame clones.
    pub fn play_artist_top_songs(&mut self, id: &str, library: bool, start: Start) {
        let map = if library {
            &self.lib_artist_detail
        } else {
            &self.artists
        };
        if let Some(artist) = map.get(id).and_then(Load::ready) {
            let tracks = if library {
                artist.top_songs.iter().take(60).cloned().collect()
            } else {
                artist.top_songs.clone()
            };
            self.play_tracks(tracks, start);
        }
    }

    /// Drops play and menu actions waiting on an album whose remaining track pages failed.
    pub(super) fn fail_incomplete_album_waiters(&mut self, id: &str, err: &lyra_core::Error) {
        let message = crate::i18n::error(err);
        let mut shown = false;
        if matches!(
            &self.pending_play,
            Some(PendingPlay::Album { id: pending, .. }) if pending == id
        ) {
            self.pending_play = None;
            self.show_error_toast(message.clone());
            shown = true;
        }
        let before = self.after_load.len();
        self.after_load
            .retain(|(target, _)| !matches!(target, MenuTarget::Album(album) if album == id));
        if self.after_load.len() != before && !shown {
            self.show_error_toast(message);
        }
    }

    /// Runs `then` once the target's album or playlist is loaded. A card or row stands for one
    /// that may never have been opened.
    pub fn once_loaded(
        &mut self,
        target: &MenuTarget,
        then: impl FnOnce(&mut Self) + Send + 'static,
    ) {
        match target {
            MenuTarget::Album(id) => self.load_album(id),
            MenuTarget::Playlist(id) => self.load_playlist(id),
            _ => {}
        }
        self.after_load.push((target.clone(), Box::new(then)));
        self.run_after_load();
    }

    fn run_after_load(&mut self) {
        for (target, then) in std::mem::take(&mut self.after_load) {
            let (loading, failed) = match &target {
                MenuTarget::Album(id) => {
                    let (loading, failed) = load_state(self.albums.get(id));
                    let complete = self.album_tracks_complete(id);
                    let waiting = loading
                        || (!complete
                            && (self.album_loads.contains_key(id)
                                || self.album_loading_more.contains(id)));
                    if !waiting && !complete {
                        (false, Some(tr!("toast.album_unavailable").to_string()))
                    } else {
                        (waiting, failed)
                    }
                }
                MenuTarget::Playlist(id) => load_state(self.playlists.get(id)),
                _ => (false, None),
            };
            if loading {
                self.after_load.push((target, then));
            } else if let Some(err) = failed {
                self.show_error_toast(err);
            } else {
                then(self);
            }
        }
    }

    /// Starts a waiting play request once its album or playlist has finished loading.
    /// A failed load drops the request and says why. What else waits for a load runs after it, so songs
    /// queued behind the request stay behind it.
    pub(crate) fn resume_pending_play(&mut self) {
        let ready = match &self.pending_play {
            Some(PendingPlay::Album { id, start }) => match self.albums.get(id) {
                Some(Load::Loading) => return,
                Some(Load::Ready(album)) => {
                    if !self.album_tracks_complete(id) {
                        return;
                    }
                    Ok((album.tracks.clone(), *start))
                }
                other => Err(load_state(other).1),
            },
            Some(PendingPlay::Playlist { id, start }) => match self.playlists.get(id) {
                Some(Load::Loading) => return,
                Some(Load::Ready(playlist)) => Ok((playlist.tracks.clone(), *start)),
                other => Err(load_state(other).1),
            },
            Some(PendingPlay::Station { .. } | PendingPlay::Remote(_)) | None => {
                return self.run_after_load();
            }
        };
        self.pending_play = None;
        match ready {
            Ok((tracks, start)) => self.play_tracks(tracks, start),
            Err(Some(why)) => self.show_error_toast(why),
            Err(None) => {}
        }
        self.run_after_load();
    }

    /// Queues `tracks` after the current song (or plays them when nothing is queued).
    pub fn play_next(&mut self, tracks: Vec<Track>) {
        self.enqueue(tracks, true);
    }

    /// Adds `tracks` after other manual requests, before any remaining shuffled songs.
    pub fn play_last(&mut self, tracks: Vec<Track>) {
        self.enqueue(tracks, false);
    }

    fn enqueue(&mut self, tracks: Vec<Track>, next: bool) {
        if self.queue.is_live_station() {
            return;
        }
        let Some(first) = tracks.iter().position(Track::is_playable_song) else {
            self.show_error_toast(tr!("toast.no_playable"));
            return;
        };
        if self.queue.current().is_none() {
            return self.play_tracks(tracks, Start::Track(first));
        }
        self.recommendations.cleared = false;
        if next {
            self.queue.play_next(tracks);
        } else {
            self.queue.play_last(tracks);
        }
        self.after_queue_change();
    }

    /// Starts the queue's song by itself, like after the one before has ended.
    ///
    /// A new queue item can replace a playing song before its final poll,
    /// even when both items have the same ID.
    fn start_current(&mut self, reason: EndReason) {
        self.start(reason, PlayedBy::Queue);
    }

    /// [`Self::start_current`], because the user asked for that song.
    pub(super) fn start_chosen(&mut self, reason: EndReason) {
        self.start(reason, PlayedBy::User);
    }

    fn start(&mut self, reason: EndReason, by: PlayedBy) {
        self.queue_drag = None;
        self.finish_history(reason);
        self.reopened_at = None;
        self.open_at(0, by);
    }

    /// Quality changes reopen the same play, even at position zero.
    pub(super) fn open_current_at(&mut self, start_ms: u64) {
        self.open_at(start_ms, PlayedBy::Queue);
    }

    /// Advances `play_seq` and tells the backend that every earlier play or stop is obsolete.
    fn next_play_seq(&mut self) -> u64 {
        self.play_seq += 1;
        self.be.playback.supersede_before(self.play_seq);
        self.play_seq
    }

    /// Stops the player, and a play that has yet to reach it.
    fn stop_player(&mut self) {
        let seq = self.next_play_seq();
        self.spawn("stop", move |be| be.playback.stop_for(seq), |_, _| false);
    }

    fn want_paused(&mut self, paused: bool) -> u64 {
        self.wants_pause = paused;
        self.be.playback.want_paused(paused)
    }

    /// Drops the answer of a poll that is already on its way, and asks again: nothing else may tell
    /// of a lost output during a pause.
    fn repeat_poll(&mut self) {
        self.transport_seq += 1;
        self.status_wake |= self.status_in_flight;
    }

    /// `chosen` is for Play.
    fn resume_player(&mut self, chosen: bool) {
        let press = (self.play_seq, self.want_paused(false));
        self.resuming = Some(press);
        self.spawn(
            "resume",
            move |be| be.playback.resume_for(press.1, chosen),
            move |s, r| {
                if s.resuming == Some(press) {
                    s.resuming = None;
                    // It may have found the player still paused. So may one that was answered and
                    // not shown, which nothing repeats if the user has paused since.
                    s.repeat_poll();
                    s.status_wake = true;
                    if !s.status_in_flight {
                        s.status_answered();
                    }
                }
                match r {
                    // A bit-perfect song opens again if its output was unplugged.
                    Err(e) if press.0 == s.play_seq => {
                        s.fail_playback(Some(crate::i18n::error(&e)))
                    }
                    _ => false,
                }
            },
        );
    }

    fn open_at(&mut self, start_ms: u64, by: PlayedBy) {
        let Some(mut track) = self.queue.current().cloned() else {
            return;
        };
        self.apply_cached_track_ids(&mut track);
        let pref = self.playback_pref();
        self.lossless_upgrade_pending = !self.lossless_active()
            && pref.wants_enhanced()
            && (self.settings.restore_since.is_some()
                || matches!(self.settings.lossless, Load::Loading | Load::Idle));
        let seq = self.next_play_seq();
        self.opening = Some(seq);
        self.want_paused(false);
        self.awaits_play = false;
        self.last_transition_seq = None;
        self.end_mix();
        self.last_prefetched_ids.clear();
        self.status_failures = 0;
        self.ended_handled = false;
        self.status = PlayerStatus {
            state: PlayerState::Loading,
            position: Duration::from_millis(start_ms),
            duration: Duration::from_millis(track.duration_ms),
            track_id: Some(track.id.clone()),
            ..Default::default()
        };
        self.progress
            .sync(start_ms as f64, track.duration_ms as f64, false, self.clock);
        self.lyric_line = None;
        self.lyric_glide = None;
        self.lyric_hand.clear();
        self.lyric_was_held = false;
        self.lyric_scroll_pending = true;
        self.now = Some(track.clone());
        self.lyrics_prep.set(true);
        let playing = track.clone();
        self.choose_volume();
        self.spawn(
            "play",
            move |be| {
                let _ = be.apply_volume();
                be.playback
                    .play_for(seq, &playing, pref, start_ms, by == PlayedBy::User)
            },
            move |s, r| s.finish_play(seq, start_ms, r),
        );
        self.hydrate_now_playing_favorites();
        // Only fetch hero-size artwork ahead of play() when it is immediately on screen;
        // lyrics, track-id enrichment, notifications, autoplay, and prefetch run once audio
        // opens so they never contend with the time-to-first-audio critical path.
        if self.fullscreen || self.mini.active {
            self.want_art(track.artwork.as_ref(), crate::art::LARGE);
        }
        self.sync_mpris();
    }

    /// Applies the answer from `play()`. A pause or seek that landed while the session was
    /// opening must win: otherwise the song starts at the old spot after the user already
    /// paused or scrubbed.
    pub(super) fn finish_play(
        &mut self,
        seq: u64,
        start_ms: u64,
        result: lyra_core::Result<StreamQuality>,
    ) -> bool {
        if self.play_seq != seq {
            return false;
        }
        self.opening = None;
        // It may have found nothing open yet.
        self.repeat_poll();
        // A poll that only says Paused can be older than the last press.
        let paused = self.wants_pause || self.status.disconnected_output.is_some();
        match result {
            Ok(q) => {
                self.last_status = self.clock;
                // Only the current play may prefetch, using the queue as it is now.
                self.prefetch();
                self.quality = Some(q);
                // Bit-perfect audio can play elsewhere than other sound with the same choice.
                if self.shows_outputs() {
                    self.refresh_output_devices();
                }
                let d = self.status.duration.as_millis() as f64;
                let pos = self.progress.position_ms(self.clock);
                let moved = (pos - start_ms as f64).abs() > 1.0;
                let at = if moved { pos } else { start_ms as f64 };
                self.status.position = Duration::from_millis(at.max(0.0) as u64);
                if paused {
                    self.progress.sync(at, d, false, self.clock);
                } else {
                    self.status.state = PlayerState::Playing;
                    self.progress.sync(at, d, true, self.clock);
                }
                if let Some(track) = self.now.clone() {
                    if !self.sync
                        && !self.offline_mode
                        && (track.artist_id.is_none() || track.album_id.is_none())
                        && super::is_catalog_song_id(&track.id)
                    {
                        let id = track.id.clone();
                        let epoch = self.catalog_gen;
                        self.spawn(
                            "track ids",
                            move |be| (id.clone(), be.catalog.song(&id)),
                            move |s, (id, res)| {
                                if epoch != s.catalog_gen {
                                    return false;
                                }
                                if let Ok(full) = res {
                                    s.remember_track_ids(&id, &full);
                                    return true;
                                }
                                false
                            },
                        );
                    }
                    self.want_art(track.artwork.as_ref(), crate::art::LARGE);
                    if !self.offline_mode {
                        self.load_lyrics(&track.id);
                    }
                    if !paused {
                        self.maybe_notify_track(&track);
                        if !self.offline_mode {
                            self.lastfm_now_playing(&track);
                        }
                    }
                }
                if !self.offline_mode {
                    self.refill_recommendations();
                }
                if moved {
                    self.progress.pin_seek(at);
                    let ms = at.max(0.0) as u64;
                    self.send_seek(ms);
                }
                if !paused && !moved && !self.offline_mode {
                    // FairPlay became ready while this AAC session was opening.
                    self.maybe_upgrade_to_lossless();
                }
            }
            Err(e @ lyra_core::Error::SongUnavailable) => {
                self.show_error_toast(crate::i18n::error(&e));
                let next = self.queue.skip_unavailable().cloned();
                if next.is_some() && !paused {
                    self.start_current(EndReason::SkipForward);
                    self.maybe_refill_station();
                    return true;
                }
                // The engine never opened a session. Invalidate pending polls
                // and leave the surviving selection ready for an explicit Play.
                self.play_seq += 1;
                self.now = next;
                self.hydrate_now_playing_favorites();
                self.quality = None;
                self.status = PlayerStatus::default();
                self.progress = Default::default();
                if !paused {
                    self.maybe_refill_station();
                    self.refill_recommendations();
                    if self.queue.can_next() {
                        // Headless backends can finish a refill inline.
                        self.go_on();
                    } else if self.recommendations.loading
                        || self.queue.station().is_some_and(|s| s.loading)
                    {
                        self.status.state = PlayerState::Ended;
                        self.wait_for_recommendations();
                    }
                }
            }
            Err(e @ lyra_core::Error::DownloadKey) => {
                log::warn!("play failed: {e}");
                let message = if self.offline_mode {
                    tr!("toast.key_expired").to_owned()
                } else {
                    crate::i18n::error(&e)
                };
                self.show_error_toast(message);
                self.finish_history(EndReason::Other);
                self.status.state = PlayerState::Error;
            }
            Err(e) => {
                self.note_session_error(&e);
                log::warn!("play failed: {e}");
                self.show_error_toast(crate::i18n::error(&e));
                self.finish_history(EndReason::Other);
                self.status.state = PlayerState::Error;
            }
        }
        self.sync_mpris();
        true
    }

    pub fn is_playing(&self) -> bool {
        matches!(
            self.status.state,
            PlayerState::Playing | PlayerState::Loading
        )
    }

    /// Sets the clock to now. It stands still while nothing is drawn, such as when paused.
    pub(super) fn catch_up_clock(&mut self) {
        if !self.sync {
            self.clock += self.clock_at.elapsed().as_secs_f64();
            self.clock_at = std::time::Instant::now();
        }
    }

    pub fn toggle_play(&mut self) {
        self.catch_up_clock();
        match self.status.state {
            PlayerState::Playing | PlayerState::Loading => {
                self.set_transport_running(false);
                let wanted = self.want_paused(true);
                self.spawn(
                    "pause",
                    move |be| be.playback.pause_for(wanted),
                    |_, _| false,
                );
            }
            PlayerState::Paused if self.old_sound == Some(self.play_seq) => {
                let pos = self.progress.position_ms(self.clock).max(0.0);
                self.open_at(pos as u64, PlayedBy::User);
            }
            PlayerState::Paused => {
                self.status.disconnected_output = None;
                self.last_status = self.clock;
                self.set_transport_running(true);
                self.resume_player(true);
                if let Some(track) = self.now.clone() {
                    self.lastfm_now_playing(&track);
                }
            }
            PlayerState::Ended => {
                let pos = self.progress.position_ms(self.clock);
                let d = self.progress.duration_ms();
                // Scrubbing back from the end and pressing play should resume there, not restart.
                if d > 0.0 && pos + 50.0 < d {
                    self.open_at(pos as u64, PlayedBy::User);
                } else {
                    self.start_chosen(EndReason::SkipForward);
                }
            }
            PlayerState::Error if self.now.is_some() && !self.stream_hold() => {
                let pos = self.progress.position_ms(self.clock).max(0.0);
                self.open_at(pos as u64, PlayedBy::User);
            }
            PlayerState::Idle | PlayerState::Error => {
                if self.stream_hold() {
                    return;
                }
                if self.queue.current().is_some() {
                    self.start_chosen(EndReason::SkipForward);
                } else if let Some(Load::Ready(shelves)) = Some(&self.home)
                    && let Some(Item::Album(a)) = shelves
                        .iter()
                        .flat_map(|s| s.items.iter())
                        .find(|i| matches!(i, Item::Album(_)))
                {
                    let id = a.id.clone();
                    let start = if self.queue.shuffle() {
                        Start::Shuffle
                    } else {
                        Start::Play
                    };
                    self.play_album(&id, start);
                }
            }
        }
    }

    pub fn next(&mut self) {
        self.skip_to_next(PlayedBy::User);
    }

    /// Goes on with a song that only arrived after the one before had ended.
    pub(super) fn go_on(&mut self) {
        self.skip_to_next(PlayedBy::Queue);
    }

    fn skip_to_next(&mut self, by: PlayedBy) {
        if self.stream_hold() || !self.queue.can_next() {
            return;
        }
        let prev = (self.status.state != PlayerState::Ended)
            .then(|| {
                self.now
                    .clone()
                    .map(|tr| (tr, self.progress.position_ms(self.clock).max(0.0) as u64))
            })
            .flatten();
        if let Some((track, listened_ms)) = prev {
            self.note_playback_outcome(&track, listened_ms, true);
        }
        if self.queue.next().is_some() {
            self.start(EndReason::SkipForward, by);
            self.maybe_refill_station();
        } else if self.recommendations.loading {
            self.status.state = PlayerState::Ended;
            self.wait_for_recommendations();
        }
    }

    pub fn prev(&mut self) {
        if self.now.is_none() {
            return;
        }
        if self.progress.position_ms(self.clock) > 3500.0 {
            self.seek_ms(0.0);
            return;
        }
        self.previous_track();
    }

    /// A swipe requests the previous song even after the restart threshold.
    pub(super) fn previous_track(&mut self) {
        if self.queue.prev().is_some() {
            self.start_chosen(EndReason::SkipBackward);
        } else if self.progress.position_ms(self.clock) > 0.0 {
            // First song, or repeat does not wrap: restart in place. Reopening the session
            // flashes Loading for the song that is already on screen.
            self.seek_ms(0.0);
        }
    }

    pub fn clear_queue(&mut self) {
        if self.queue.is_live_station() {
            return;
        }
        self.queue_seq += 1;
        if self.queue.is_track_station() {
            self.queue_drag = None;
            if self.queue.clear_station_user_queued() {
                self.prefetch();
                self.sync_mpris();
            }
            return;
        }
        self.queue_drag = None;
        self.queue.clear_upcoming();
        self.reset_recommendations();
        self.recommendations.cleared = true;
        self.prefetch();
        self.sync_mpris();
    }

    fn set_transport_running(&mut self, running: bool) {
        self.repeat_poll();
        self.status.state = if running {
            PlayerState::Playing
        } else {
            PlayerState::Paused
        };
        let pos = self.progress.position_ms(self.clock);
        self.progress
            .sync(pos, self.progress.duration_ms(), running, self.clock);
        if let Some(mix) = &mut self.mix {
            mix.set_playing(running, self.clock);
        }
        self.sync_mpris();
    }

    pub fn edit_queue(&mut self, k: usize, id: &str, edit: QueueEdit) {
        if self.queue.edit_upcoming(k, id, edit) {
            self.after_queue_change();
        }
    }

    pub fn jump_upcoming(&mut self, k: usize) {
        if self.queue.station().is_some() {
            return;
        }
        let prev = (self.status.state != PlayerState::Ended)
            .then(|| {
                self.now
                    .clone()
                    .map(|tr| (tr, self.progress.position_ms(self.clock).max(0.0) as u64))
            })
            .flatten();
        if self.queue.jump_upcoming(k).is_some() {
            if let Some((prev_track, listened_ms)) = prev {
                self.note_playback_outcome(&prev_track, listened_ms, true);
            }
            self.start_chosen(EndReason::SkipForward);
        }
    }

    pub fn seek_ms(&mut self, ms: f64) {
        self.catch_up_clock();
        // After Stop there is nothing to seek in.
        let stopped = self.now.is_none() || self.status.state == PlayerState::Idle;
        if stopped || self.stream_hold() {
            return;
        }
        let d = self.progress.duration_ms();
        let ms = if d > 0.0 {
            ms.clamp(0.0, d)
        } else {
            ms.max(0.0)
        };
        let mut playing = matches!(
            self.status.state,
            PlayerState::Playing | PlayerState::Loading
        );
        let resume_from_end = self.status.state == PlayerState::Ended && (d <= 0.0 || ms + 1.0 < d);
        if resume_from_end && self.old_sound == Some(self.play_seq) {
            self.open_current_at(ms as u64);
            return;
        }
        if resume_from_end {
            // Dragging back from the end should play from the drop point, not sit frozen on Ended.
            self.status.state = PlayerState::Playing;
            playing = true;
        }
        self.reopened_at = None;
        self.status.position = Duration::from_millis(ms as u64);
        self.progress.sync(ms, d, playing, self.clock);
        self.end_mix();
        self.ended_handled = false;
        self.lyric_glide = None;
        let sung = self.lyric_time(ms);
        self.lyric_line = self.lyric_index(sung);
        self.lyric_fill_ms = self.lyric_fill(sung, false).0;
        self.lyric_scroll_pending = true;
        if self.status.state == PlayerState::Error
            && (self.awaits_play || self.bit_perfect_enabled())
        {
            // The player may still have a different song from the queue.
            // Save the displayed position for the next explicit Play.
            self.progress.clear_seek_pin();
            self.sync_mpris();
            return;
        }
        self.progress.pin_seek(ms);
        let seek_to = ms as u64;
        self.send_seek(seek_to);
        if resume_from_end {
            self.resume_player(false);
        }
        self.sync_mpris();
    }

    /// A seek reopens the stream, which can fail like `play` does. Nothing else reports that.
    fn send_seek(&mut self, ms: u64) {
        self.seek_seq += 1;
        self.transport_seq += 1;
        // The player is asked where it is once it has got there.
        self.last_status = self.clock;
        let (play, seek) = (self.play_seq, self.seek_seq);
        self.spawn(
            "seek",
            move |be| {
                let sought = be.playback.seek(ms);
                let st = sought.is_err().then(|| be.playback.status().ok());
                (sought, st.flatten())
            },
            move |s, (sought, st)| {
                if let Err(e) = sought {
                    return s.seek_failed(play, seek, e, st);
                }
                let latest = (play, seek) == (s.play_seq, s.seek_seq);
                // The player is there now, so polls sent from here on are right about where it
                // is, even in the next song. One still on its way may not be. While the song
                // opens, `finish_play` seeks again, and the bar has to stay put for that.
                if latest && s.status.state != PlayerState::Loading {
                    s.transport_seq += 1;
                    s.progress.clear_seek_pin();
                }
                if latest && s.status.state == PlayerState::Playing {
                    s.status_wake = true;
                    if !s.status_in_flight {
                        s.status_answered();
                    }
                }
                false
            },
        );
    }

    /// `st` is what the player said right after it refused the seek.
    fn seek_failed(
        &mut self,
        play: u64,
        seek: u64,
        e: lyra_core::Error,
        st: Option<PlayerStatus>,
    ) -> bool {
        if (play, seek) != (self.play_seq, self.seek_seq) || self.awaits_play {
            return false;
        }
        // The song had failed before the seek got there, and no poll had told the app yet. It may
        // be the queued song, so this goes the way of any other poll that reports a failure.
        if let Some(mut st) = st.filter(|st| st.state == PlayerState::Error && st.failure.is_some())
        {
            log::warn!("seek failed, the song had stopped: {e}");
            // Polls already on their way are older than this one.
            self.transport_seq += 1;
            self.progress.clear_seek_pin();
            if st.track_id.as_deref() == self.now.as_ref().map(|now| now.id.as_str()) {
                st.position = self.status.position;
            }
            return self.apply_status(st);
        }
        log::warn!("seek failed: {e}");
        self.note_session_error(&e);
        self.progress.clear_seek_pin();
        self.fail_playback(Some(crate::i18n::error(&e)))
    }

    /// Opens a song whose stream died again, where it stopped: its address expires during a long
    /// pause, and an outage can outlast the download's retries. False if it just did that.
    fn reopen_failed(&mut self, pos: f64) -> bool {
        if self.reopened_at.is_some_and(|at| pos < at + PROGRESS_MS) {
            return false;
        }
        self.open_current_at(pos as u64);
        self.reopened_at = Some(pos);
        true
    }

    /// Says why the song stopped, and goes on with the next one. Not without a connection, which
    /// that one needs too, nor when no song played since the last time.
    fn give_up(&mut self, failure: Option<Failure>) -> bool {
        let title = self.now.as_ref().map_or("", |track| &track.title);
        let message = match failure {
            Some(Failure::Connection) => {
                let message = tr!("toast.connection_lost");
                return self.fail_playback(Some(message.into()));
            }
            Some(Failure::Other(why)) => tr!(
                "toast.play_failed_why",
                title = title,
                error = crate::i18n::error_text(&why)
            ),
            None => tr!("toast.play_failed", title = title),
        };
        let stuck = std::mem::replace(&mut self.gave_up, true) || self.stream_hold();
        if !stuck && self.queue.next().is_some() {
            self.start_current(EndReason::Other);
            self.maybe_refill_station();
            self.show_error_toast(message);
            return true;
        }
        self.fail_playback(Some(message))
    }

    pub fn seek_by(&mut self, delta_ms: f64) {
        self.catch_up_clock();
        let pos = self.progress.position_ms(self.clock);
        self.seek_ms(pos + delta_ms);
    }

    /// Escape dismisses the topmost layer: the full-screen lyrics or Playing Next
    /// panel first, then Now Playing itself, then an overlay sidebar, then the inspector.
    pub fn escape_key(&mut self) -> bool {
        if self.fullscreen {
            if self.fs_panel != Panel::None {
                self.fs_panel = Panel::None;
                return true;
            }
            self.fullscreen = false;
            return true;
        }
        if self.sidebar_overlay {
            self.sidebar_overlay = false;
            return true;
        }
        if self.panel != Panel::None {
            self.panel = Panel::None;
            return true;
        }
        false
    }

    /// Arrow-key volume. One step is 5%, matching a short slider nudge.
    pub fn nudge_volume(&mut self, delta: f32) {
        self.set_volume(self.volume + delta);
        self.save_soon();
        self.dirty = true;
    }

    /// Ctrl/Cmd+L: leave Now Playing and show the playing song in its list.
    ///
    /// Stays on an album, playlist, or Songs view that already contains it.
    /// Otherwise opens the track's album. The row scroll waits until that
    /// album's tracks are loaded.
    pub fn go_to_current(&mut self, tx: &mut Tx) {
        if self.mini.active {
            self.set_miniplayer(false, tx);
        }
        self.open_current();
        self.follow_current_row(tx);
    }

    fn open_current(&mut self) {
        if self.now.is_none() {
            return;
        }
        self.fullscreen = false;
        if self.current_row_key().is_none()
            && let Some(album) = self.now.as_ref().and_then(|t| t.album_id.clone())
        {
            self.go(Page::Album(album));
        }
        self.reveal_current = true;
    }

    /// Virtual-row key (`id-index`) or the library row key for the playing song.
    fn current_row_key(&self) -> Option<String> {
        let track = self.now.as_ref()?;
        let at = |tracks: &[Track]| tracks.iter().position(|t| t.id == track.id);
        // Rows are numbered as shown, sorted and filtered.
        let shown = |tracks: &[Track], order: &[usize]| {
            order.iter().position(|&i| tracks[i].id == track.id)
        };
        match &self.page {
            Page::Album(id) => {
                let i = at(&self.albums.get(id)?.ready()?.tracks)?;
                Some(format!("{}-{i}", track.id))
            }
            Page::Playlist(id) => {
                let tracks = &self.playlists.get(id)?.ready()?.tracks;
                let i = shown(tracks, &self.shown_playlist_tracks(id, tracks))?;
                Some(format!("{}-{i}", track.id))
            }
            Page::Library(LibTab::Songs) => {
                let tracks = self.lib_songs.ready()?;
                let i = shown(tracks, &self.shown_library_songs(tracks))?;
                Some(format!("row-{}-{i}", track.id))
            }
            _ => None,
        }
    }

    /// Reveals and focuses the track named by an album `?i=` or song link once its album has
    /// loaded and the album track list has been laid out. The row may be far beyond the album
    /// page's mounted virtual window; the virtual list scroll request materializes it, focus
    /// makes it the keyboard/assistive target, and a polite announcement says which song and
    /// album are being shown.
    pub(crate) fn follow_linked_album_song(&mut self, tx: &mut Tx) -> bool {
        if !self.linked_album_reveal {
            return false;
        }
        if !self.render_active() || !tx.window_visible() {
            return false;
        }
        let Some(song) = self.linked_album_song.clone() else {
            self.linked_album_reveal = false;
            return false;
        };
        let Page::Album(id) = &self.page else {
            self.linked_album_reveal = false;
            return false;
        };
        let target = match self.albums.get(id) {
            Some(Load::Ready(album)) => album
                .tracks
                .iter()
                .enumerate()
                .find(|(_, track)| track.id == song)
                .map(|(index, track)| {
                    (
                        format!("{}-{}", track.id, index),
                        track.title.clone(),
                        album.title.clone(),
                    )
                }),
            Some(Load::Failed(_)) => None,
            _ => return false,
        };
        let Some((row_key, song_title, album_title)) = target else {
            self.linked_album_reveal = false;
            return false;
        };
        if self.motion_reduced() {
            tx.scroll_center_in_instant("scroll", row_key.clone());
        } else {
            tx.scroll_center_in("scroll", row_key.clone());
        }
        // The virtual list owns the row element's key (the inner row key is replaced by the
        // virtual row key), so focus that same revealed key rather than a `row-...` key.
        tx.focus_when_shown_in("scroll", row_key, true);
        tx.announce(
            tr!(
                "toast.link_song_revealed",
                song = song_title,
                album = album_title
            ),
            rune::LiveRegion::Polite,
        );
        self.linked_album_reveal = false;
        true
    }

    /// Scrolls the playing row to the centre once it is in the tree.
    fn follow_current_row(&mut self, tx: &mut Tx) -> bool {
        if !self.reveal_current || !self.render_active() {
            return false;
        }
        if let Some(key) = self.current_row_key() {
            self.reveal_current = false;
            if self.motion_reduced() {
                tx.scroll_center_in_instant("scroll", key);
            } else {
                tx.scroll_center_in("scroll", key);
            }
            return true;
        }
        let waiting = match &self.page {
            Page::Album(id) => {
                matches!(self.albums.get(id), None | Some(Load::Idle | Load::Loading))
            }
            _ => false,
        };
        if !waiting {
            self.reveal_current = false;
        }
        false
    }

    pub fn toggle_mute(&mut self) {
        if self.bit_perfect_enabled() {
            return;
        }
        if self.volume > 0.0 {
            self.unmuted_volume = self.volume;
            self.set_volume(0.0);
        } else {
            self.set_volume(self.unmuted_volume);
        }
        self.save_soon();
    }

    pub fn set_volume(&mut self, v: f32) {
        if self.bit_perfect_enabled() {
            return;
        }
        self.volume = v.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.unmuted_volume = self.volume;
        } else {
            #[cfg(feature = "real")]
            lyra_player::sound::stop();
        }
        self.choose_volume();
        self.spawn("volume", |be| be.apply_volume(), |_, _| false);
        self.sync_mpris();
    }

    /// The volume while its slider is dragged: heard at once, and kept by [`Self::set_volume`]
    /// on release.
    pub fn preview_volume(&mut self, v: f32) {
        if self.bit_perfect_enabled() {
            return;
        }
        let before = (self.volume * 100.0).round();
        self.volume = v.clamp(0.0, 1.0);
        if (self.volume * 100.0).round() != before {
            self.choose_volume();
            self.spawn("volume", |be| be.apply_volume(), |_, _| false);
        }
    }

    pub(super) fn choose_volume(&self) {
        self.be.choose_volume((self.volume * 100.0).round() as u8);
    }

    pub fn stop_playback(&mut self) {
        self.finish_history(EndReason::Stop);
        // Drop in-flight status and play callbacks so Stop cannot be undone by a late poll.
        self.stop_player();
        // An album or station that is still loading must not start either.
        self.pending_play = None;
        self.last_transition_seq = None;
        self.end_mix();
        self.last_prefetched_ids.clear();
        self.status_failures = 0;
        self.status_wake = false;
        self.status.state = PlayerState::Idle;
        self.status.position = Duration::ZERO;
        self.progress
            .sync(0.0, self.progress.duration_ms(), false, self.clock);
        self.ended_handled = false;
        self.sync_mpris();
    }

    fn after_queue_change(&mut self) {
        self.refill_recommendations();
        self.prefetch();
        self.sync_mpris();
    }

    pub fn toggle_shuffle(&mut self) {
        if self.queue.station().is_some() {
            return;
        }
        let on = !self.queue.shuffle();
        self.queue.set_shuffle(on);
        self.after_queue_change();
    }

    pub fn cycle_repeat(&mut self) {
        self.set_repeat(self.queue.repeat.cycle());
    }

    pub fn set_repeat(&mut self, repeat: Repeat) {
        if self.queue.station().is_some() {
            return;
        }
        self.queue.repeat = repeat;
        // Repeat drops the waiting picks but keeps the station, which carries on afterwards.
        if self.repeat() != Repeat::Off {
            self.queue.clear_suggestions();
        }
        self.after_queue_change();
    }

    pub fn repeat(&self) -> Repeat {
        self.queue.repeat()
    }

    pub(super) fn prefetch(&mut self) {
        // An empty list tells the player to discard obsolete prebuffered audio.
        // Under Repeat One, or when the next song on natural end has the same ID as
        // the current song (`[A, A, B]`, single-track Repeat All), pass `&[]` so the
        // engine ends cleanly and the tested `PlayerState::Ended` path repeats or
        // advances without desyncing.
        let upcoming = if self.repeat() == Repeat::One {
            Vec::new()
        } else {
            let cur_id = self.queue.current().map(|t| t.id.as_str());
            if self
                .queue
                .next_on_end()
                .is_some_and(|next| Some(next.id.as_str()) == cur_id)
            {
                Vec::new()
            } else {
                let mut list = self.queue.upcoming(2);
                if list.len() >= 2 && list[0].id == list[1].id {
                    list.truncate(1);
                }
                list
            }
        };
        for track in &upcoming {
            if !track.id.is_empty() && !self.last_prefetched_ids.iter().any(|id| id == &track.id) {
                if self.last_prefetched_ids.len() >= 32 {
                    self.last_prefetched_ids.remove(0);
                }
                self.last_prefetched_ids.push(track.id.clone());
            }
        }
        let pref = self.playback_pref();
        self.spawn(
            "prefetch",
            move |be| be.playback.prefetch(&upcoming, pref),
            |_, _| false,
        );
    }

    /// Periodic drift checks, plus an immediate status check on output drain.
    pub fn tick(&mut self, t: f64, tx: &mut Tx) -> bool {
        self.clock = t;
        self.clock_at = std::time::Instant::now();
        // Rune stops drawing hidden/minimized/occluded windows, but `poll` and due timers
        // still run. Gate app-owned visual timers and render prep here while keeping audio
        // status polling, history/scrobbling, downloads, updates and DRM restore running.
        let rendering = self.render_active() && tx.window_visible();
        if self.fullscreen != self.fullscreen_was_open {
            if !self.fullscreen {
                let session = self.fullscreen_session;
                let token = super::FS_DEPARTED_TOKEN.wrapping_add(session);
                tx.on_anim_complete(token, move |s: &mut Lyra, _finished, tx| {
                    // The spring can retire with finished == false. A reopened session
                    // has its own token and must keep the shell under the wash.
                    if !s.fullscreen && s.fullscreen_session == session && !s.fullscreen_departed {
                        s.fullscreen_departed = true;
                        s.fullscreen_fallback_at = 0.0;
                        tx.instant();
                    }
                });
                // Recover a missed completion, such as one lost while the window was hidden.
                self.fullscreen_fallback_at = t + 1.2;
            } else if !self.fullscreen_covered || !self.fullscreen_landed {
                self.fullscreen_fallback_at = t + 0.5;
            }
            self.fullscreen_was_open = self.fullscreen;
        }
        if rendering && self.lyrics_prep.get() {
            if crate::ui::lyrics::prepare_big(self, std::time::Duration::from_millis(2)) {
                self.lyrics_prep.set(false);
            } else {
                tx.wake_after(Duration::from_millis(16));
            }
        }
        let mut changed = false;
        if rendering {
            changed |= self.follow_linked_album_song(tx);
            changed |= self.follow_current_row(tx);
        }
        if rendering && self.fullscreen_fallback_at > 0.0 {
            if t >= self.fullscreen_fallback_at {
                self.fullscreen_fallback_at = 0.0;
                let mut finished = false;
                if self.fullscreen {
                    if !self.fullscreen_covered {
                        self.fullscreen_covered = true;
                        finished = true;
                    }
                    if !self.fullscreen_landed {
                        self.fullscreen_landed = true;
                        finished = true;
                    }
                } else if !self.fullscreen_departed {
                    self.fullscreen_departed = true;
                    finished = true;
                }
                changed |= finished;
            } else {
                tx.wake_after(Duration::from_secs_f64(self.fullscreen_fallback_at - t));
            }
        }
        // AutoPlay queue refill/retry is background playback work and must keep running while
        // hidden, including a queue that ran out at the end of a song. Its queue changes are
        // only a visual repaint request when the window is actually rendering; showing the
        // window marks it dirty and rebuilds from the updated state.
        let retried = self.retry_recommendations(tx);
        if rendering {
            changed |= retried;
        }
        if rendering && let Some(at) = self.fullscreen_detail_at {
            if !self.fullscreen || t >= at {
                self.fullscreen_detail_at = None;
                changed |= self.fullscreen;
            } else {
                tx.wake_after(Duration::from_secs_f64(at - t));
            }
        }
        // Redraw the setup progress bar while the libraries download.
        if rendering && self.settings.installing {
            tx.wake_after(Duration::from_millis(150));
            changed = true;
        }
        if !self.sync
            && let Some(wake) = self.poll_drm_restore()
        {
            tx.wake_after(wake);
        }
        if rendering && let Some(toast) = &self.toast {
            if toast.until <= t {
                self.toast = None;
                changed = true;
            } else {
                let left = toast.until - t;
                tx.wake_after(Duration::from_secs_f64(left.max(0.05)));
            }
        }
        if self.now.is_some() {
            let playing = self.status.state == PlayerState::Playing;
            let loading = self.status.state == PlayerState::Loading;
            let poll_active = playing || loading;
            let interval = if loading || self.be.mock { 0.25 } else { 1.0 };
            let poll_due = self.status_wake || (poll_active && t - self.last_status >= interval);
            if poll_due && !self.sync && !self.status_in_flight {
                self.poll_status(t);
            }
            if rendering {
                self.progress.tick(t);
            }
            if !(rendering && self.lyrics_on_screen()) {
                // Hidden line changes need no view commits. Recompute from the
                // current playhead when the lyrics panel opens again.
                self.lyric_line = None;
                self.lyric_glide = None;
                self.lyric_fill_ms = None;
                let delay = if rendering {
                    self.playing_wake(t, interval)
                } else {
                    self.status_wake(t, interval)
                };
                if let Some(delay) = delay {
                    tx.wake_after(delay);
                }
                return changed;
            }
            let pos = self.lyric_time(self.progress.position_ms(t));
            let line = self.lyric_index(pos);
            let mut lyric_changed = false;
            if line != self.lyric_line {
                self.lyric_line = line;
                lyric_changed = true;
                self.lyric_scroll_pending = true;
            }
            lyric_changed |= self.update_lyric_glide(pos);
            let held = self.lyric_hand.held(t);
            let release = self.lyric_was_held && !held;
            lyric_changed |= held != self.lyric_was_held;
            self.lyric_was_held = held;
            if held {
                if playing || self.lyric_scroll_pending {
                    tx.wake_after(Duration::from_millis(200));
                }
            } else if release || self.lyric_scroll_pending {
                self.follow_lyrics(tx);
            }
            let (fill, lyric_wake) = self.lyric_fill(pos, playing);
            if fill != self.lyric_fill_ms {
                self.lyric_fill_ms = fill;
                lyric_changed = true;
            }
            if poll_active {
                let wake = lyric_wake
                    .into_iter()
                    .chain(self.playing_wake(t, interval))
                    .min()
                    .unwrap_or(Duration::from_secs(1));
                tx.wake_after(wake);
            }
            if lyric_changed && !changed {
                changed = !self.invalidate_lyric_region(tx);
            }
        }
        changed
    }

    /// Wakeup for the hidden-window background status poll only (no visual progress steps).
    fn status_wake(&self, t: f64, interval: f64) -> Option<Duration> {
        if !matches!(
            self.status.state,
            PlayerState::Playing | PlayerState::Loading
        ) {
            return None;
        }
        (!self.sync).then(|| Duration::from_secs_f64((interval - (t - self.last_status)).max(0.05)))
    }

    fn playing_wake(&self, t: f64, interval: f64) -> Option<Duration> {
        let status = self.status_wake(t, interval);
        if self.status.state != PlayerState::Playing {
            return status;
        }
        self.progress
            .next_step_delay(t)
            .into_iter()
            .chain(status)
            .min()
    }

    pub(super) fn fail_playback(&mut self, toast: Option<String>) -> bool {
        if self.status.state == PlayerState::Error {
            return false;
        }
        let pos = self.progress.position_ms(self.clock);
        self.progress
            .sync(pos, self.progress.duration_ms(), false, self.clock);
        self.end_mix();
        self.finish_history(EndReason::Other);
        self.status.state = PlayerState::Error;
        // A status read before this must not replace the error and where the song stopped.
        if self.opening == Some(self.play_seq) {
            // The song may have yet to start, and must not do so behind the error.
            self.stop_player();
        } else {
            self.play_seq += 1;
        }
        if let Some(msg) = toast {
            self.show_error_toast(msg);
        }
        self.sync_mpris();
        true
    }

    fn poll_status(&mut self, t: f64) {
        self.status_wake = false;
        self.last_status = t;
        self.status_in_flight = true;
        let (play, transport) = (self.play_seq, self.transport_seq);
        self.spawn(
            "status",
            |be| be.playback.status(),
            move |s, r| {
                // An answer from before a seek or a pause would undo it on screen.
                if transport != s.transport_seq {
                    s.status_answered();
                    return false;
                }
                s.on_status(play, r)
            },
        );
    }

    /// Handles a seamless backend-initiated transition (gapless, crossfade, or AutoMix)
    /// when `status.transition_seq` advances or `status.track_id` flips without ending the stream.
    /// The queued song can also fail as it takes over, before any poll saw it playing. The app
    /// moves on to it all the same, so that the error and Play are about that song.
    ///
    /// `st` is rewritten when the app shows another song than the one that failed.
    fn maybe_accept_seamless_transition(&mut self, st: &mut PlayerStatus) -> TransitionOutcome {
        if !matches!(
            st.state,
            PlayerState::Playing | PlayerState::Paused | PlayerState::Error
        ) {
            return TransitionOutcome::None;
        }
        let Some(cur_id) = self.now.as_ref().map(|cur| cur.id.as_str()) else {
            return TransitionOutcome::None;
        };
        let Some(engine_id) = st.track_id.as_deref() else {
            return TransitionOutcome::None;
        };
        let id_changed = engine_id != cur_id;
        let seq_advanced = match self.last_transition_seq {
            None => {
                // Establish the engine's monotonic transition_seq baseline on the first
                // Playing/Paused poll for this play without treating prior session transitions
                // as a new advance. Fast A->B transitions are still caught by `id_changed`.
                self.last_transition_seq = Some(st.transition_seq);
                false
            }
            Some(prev) => st.transition_seq > prev,
        };
        if !seq_advanced && !id_changed {
            return TransitionOutcome::None;
        }

        let expected_next_id = self.queue.next_on_end().map(|t| t.id.clone());
        if expected_next_id.as_deref() == Some(engine_id) {
            self.queue_drag = None;
            self.finish_history(EndReason::Natural);
            let prev = self.now.clone();
            let Some(track) = self.queue.on_ended().cloned() else {
                return TransitionOutcome::None;
            };
            self.apply_seamless_track(st, prev, track);
            return TransitionOutcome::Accepted;
        }

        // Ignore unrelated track IDs when no transition sequence advance or prior prefetch
        // could explain them.
        let was_prefetched = self.last_prefetched_ids.iter().any(|id| id == engine_id);
        if !seq_advanced && !was_prefetched {
            return TransitionOutcome::None;
        }
        // If `transition_seq` jumped while `engine_id` still matches the current track (and the
        // queue didn't expect `cur_id` next), sync the baseline counter without skipping ahead.
        if !id_changed {
            self.last_transition_seq = Some(st.transition_seq);
            return TransitionOutcome::None;
        }

        // Late queue edit (Play Next / remove / reorder / shuffle / Repeat One) after the engine
        // already committed to an older prefetched track: adopt it if still queued (outside
        // Repeat One), otherwise cleanly start the intended next track instead of desyncing.
        if self.repeat() != Repeat::One
            && let Some((adopted, _)) = self.queue.adopt_upcoming(engine_id)
        {
            self.queue_drag = None;
            self.finish_history(EndReason::Natural);
            let prev = self.now.clone();
            self.apply_seamless_track(st, prev, adopted);
            return TransitionOutcome::Accepted;
        }

        // A refused output waits for the user: with the device gone, the intended song would open
        // on another one at full level. So does one that was unplugged, which only pauses the
        // player, and a failure does not end a pause either. That song is only shown, and Play
        // opens it.
        let hold = match st.state {
            PlayerState::Paused => true,
            PlayerState::Error => {
                self.status.state == PlayerState::Paused || self.refused_output(st).is_some()
            }
            _ => false,
        };
        if hold {
            if st.state == PlayerState::Paused {
                // The player still has the song that is not wanted, and must not resume it. In
                // the error state, Play opens the one shown, which lets go of the other.
                if st.disconnected_output != self.status.disconnected_output
                    && let Some(device) = &st.disconnected_output
                {
                    self.show_info_toast(tr!("toast.output_gone", device = device));
                }
                self.status.state = PlayerState::Paused;
            }
            self.awaits_play = true;
            let prev = self.now.clone();
            let Some(next) = self.queue.on_ended().cloned().or_else(|| prev.clone()) else {
                return TransitionOutcome::None;
            };
            self.queue_drag = None;
            self.finish_history(EndReason::Natural);
            self.quality = None;
            *st = PlayerStatus {
                state: PlayerState::Error,
                track_id: Some(next.id.clone()),
                transition_seq: st.transition_seq,
                failure: st.failure.take(),
                ..Default::default()
            };
            self.apply_seamless_track(st, prev, next);
            return TransitionOutcome::Accepted;
        }

        if let Some(prev_track) = self.now.clone() {
            let listened_ms = prev_track
                .duration_ms
                .max(self.progress.position_ms(self.clock).max(0.0) as u64);
            self.note_playback_outcome(&prev_track, listened_ms, false);
        }
        if self.queue.on_ended().is_some() {
            self.start_current(EndReason::Natural);
            self.maybe_refill_station();
        } else {
            self.finish_history(EndReason::Natural);
            self.stop_player();
            self.last_transition_seq = None;
            self.last_prefetched_ids.clear();
            self.ended_handled = true;
            self.status_failures = 0;
            let dur = self.progress.duration_ms();
            self.status.state = PlayerState::Ended;
            self.status.position = Duration::from_millis(dur.max(0.0) as u64);
            self.progress.sync(dur, dur, false, self.clock);
            self.wait_for_recommendations();
            self.sync_mpris();
        }
        TransitionOutcome::Replaced
    }

    /// Why the output refused to play bit-perfect sound. Nothing may open it again except the
    /// user, who sees which device that is.
    fn refused_output<'a>(&self, st: &'a PlayerStatus) -> Option<&'a str> {
        match &st.failure {
            Some(Failure::Other(error)) if error.starts_with("output: ") => {
                self.bit_perfect_enabled().then_some(error.as_str())
            }
            _ => None,
        }
    }

    fn apply_seamless_track(&mut self, st: &PlayerStatus, prev: Option<Track>, mut track: Track) {
        self.last_transition_seq = Some(st.transition_seq);
        self.reopened_at = None;
        self.last_prefetched_ids.clear();
        if let Some(prev_track) = prev {
            let listened_ms = prev_track
                .duration_ms
                .max(self.progress.position_ms(self.clock).max(0.0) as u64);
            self.note_playback_outcome(&prev_track, listened_ms, false);
        }
        self.apply_cached_track_ids(&mut track);
        self.ended_handled = false;
        self.status_failures = 0;
        self.lyric_line = None;
        self.lyric_glide = None;
        self.lyric_hand.clear();
        self.lyric_was_held = false;
        self.lyric_scroll_pending = true;
        self.now = Some(track.clone());
        self.lyrics_prep.set(true);
        let pos = st.position.as_millis() as f64;
        let dur = if st.duration.is_zero() {
            track.duration_ms as f64
        } else {
            st.duration.as_millis() as f64
        };
        self.progress
            .sync(pos, dur, st.state == PlayerState::Playing, self.clock);
        if st.quality.is_some() {
            self.quality = st.quality.clone();
        }
        if !self.sync
            && !self.offline_mode
            && (track.artist_id.is_none() || track.album_id.is_none())
            && super::is_catalog_song_id(&track.id)
        {
            let id = track.id.clone();
            let epoch = self.catalog_gen;
            self.spawn(
                "track ids",
                move |be| (id.clone(), be.catalog.song(&id)),
                move |s, (id, res)| {
                    if epoch != s.catalog_gen {
                        return false;
                    }
                    if let Ok(full) = res {
                        s.remember_track_ids(&id, &full);
                        return true;
                    }
                    false
                },
            );
        }
        self.want_art(track.artwork.as_ref(), crate::art::LARGE);
        if !self.offline_mode {
            self.load_lyrics(&track.id);
        }
        if st.state == PlayerState::Playing {
            self.maybe_notify_track(&track);
            if !self.offline_mode {
                self.lastfm_now_playing(&track);
            }
        }
        if !self.offline_mode {
            self.maybe_refill_station();
            self.refill_recommendations();
        }
        // After a failure, opening the song again does this.
        if st.state != PlayerState::Error {
            self.prefetch();
        }
        self.hydrate_now_playing_favorites();
    }

    /// No poll is out. Sends the next one if something asked for it meanwhile.
    fn status_answered(&mut self) {
        self.status_in_flight = false;
        if self.status_wake && self.now.is_some() && !self.sync {
            self.poll_status(self.clock);
        }
    }

    pub(super) fn on_status(&mut self, seq: u64, r: lyra_core::Result<PlayerStatus>) -> bool {
        self.status_answered();
        // While the output changes the player can be empty for a moment. What the song did before
        // that decides how it goes on.
        if seq != self.play_seq || self.switching_output == Some(seq) || self.awaits_play {
            return false;
        }
        let st = match r {
            Ok(st) => {
                self.status_failures = 0;
                st
            }
            Err(err @ lyra_core::Error::DownloadKey) => {
                let message = if self.offline_mode {
                    tr!("toast.key_expired").to_owned()
                } else {
                    crate::i18n::error(&err)
                };
                return self.fail_playback(Some(message));
            }
            Err(err) => {
                self.note_session_error(&err);
                self.status_failures = self.status_failures.saturating_add(1);
                if self.status_failures < STATUS_FAILURES {
                    return false;
                }
                log::warn!("playback status failed: {err}");
                return self.fail_playback(None);
            }
        };
        self.apply_status(st)
    }

    /// Shows what the player reported about the current play.
    fn apply_status(&mut self, mut st: PlayerStatus) -> bool {
        // A session still opening reports Idle; keep showing Loading until play() answers.
        let opening =
            self.status.state == PlayerState::Loading || self.opening == Some(self.play_seq);
        if opening && st.state == PlayerState::Idle {
            return false;
        }
        // The last press has yet to reach the player. If the screen went back to what was before,
        // the next press would do the opposite of what it is meant to.
        let late = match st.state {
            PlayerState::Paused => self.resuming.is_some_and(|(play, _)| play == self.play_seq),
            PlayerState::Playing | PlayerState::Loading => self.wants_pause,
            _ => false,
        };
        if late {
            return false;
        }
        let pos = st.position.as_millis() as f64;
        // A poll that left before a seek (often an Ended at the old end) must not snap the
        // bar back or skip to the next song.
        if self.progress.seek_pending_mismatch(pos) {
            return false;
        }
        self.progress.clear_seek_pin();
        if std::mem::take(&mut self.mix_stale) {
            st.blend = None;
        }
        let before = st.blend.as_ref().and_then(|_| self.now.clone());
        let mut changed = match self.maybe_accept_seamless_transition(&mut st) {
            TransitionOutcome::None => false,
            TransitionOutcome::Accepted => true,
            TransitionOutcome::Replaced => {
                self.end_mix();
                return true;
            }
        };
        // Another song than the failed one is shown from its start.
        let pos = st.position.as_millis() as f64;
        changed |= self.sync_mix(&st, before);
        changed |= st.state != self.status.state;
        let dur = if st.duration.is_zero() {
            self.progress.duration_ms()
        } else {
            st.duration.as_millis() as f64
        };
        changed |= self
            .progress
            .sync_soft(pos, dur, st.state == PlayerState::Playing, self.clock);
        if st.quality.is_some() && st.quality != self.quality {
            self.quality = st.quality.clone();
            changed = true;
        }
        // Paused at the end is a scrub, not a finished song. Don't skip or flip to Ended.
        if self.status.state == PlayerState::Paused && st.state == PlayerState::Ended {
            return changed;
        }
        if st.state == PlayerState::Paused
            && st.disconnected_output != self.status.disconnected_output
            && let Some(device) = &st.disconnected_output
        {
            self.show_info_toast(tr!("toast.output_gone", device = device));
            changed = true;
        }
        // Only accepted polls describe what actually played. Prefetch, stale
        // responses and the optimistic transport state must never count.
        changed |= self.tick_play_sinks(&st);
        let ended = st.state == PlayerState::Ended;
        let failed = st.state == PlayerState::Error && self.status.state != PlayerState::Error;
        // A paused song stays silent: Play opens it again.
        let paused = self.status.state == PlayerState::Paused;
        if failed && !paused {
            if let Some(error) = self.refused_output(&st) {
                let message = crate::i18n::error_text(error).into_owned();
                self.awaits_play = true;
                // The failed song may have taken over in this very poll.
                self.status = PlayerStatus {
                    state: self.status.state,
                    ..st
                };
                return self.fail_playback(Some(message));
            }
            return self.reopen_failed(pos) || self.give_up(st.failure);
        }
        if st.state == PlayerState::Playing && pos >= PROGRESS_MS {
            self.gave_up = false;
        }
        // Play can move bit-perfect sound, and the device is only known once it is open.
        if st.output != self.status.output && self.shows_outputs() {
            self.refresh_output_devices();
        }
        self.status = st;
        if changed || ended {
            self.sync_mpris();
        }
        if ended && !self.ended_handled {
            self.ended_handled = true;
            if let Some(prev_track) = self.now.clone() {
                let listened_ms = prev_track.duration_ms.max(pos.max(0.0) as u64);
                self.note_playback_outcome(&prev_track, listened_ms, false);
            }
            if self.queue.on_ended().is_some() {
                self.start_current(EndReason::Natural);
            } else {
                self.wait_for_recommendations();
            }
            self.maybe_refill_station();
            return true;
        }
        changed
    }
}

/// Whether it is still loading, and why it failed.
fn load_state<T>(load: Option<&Load<T>>) -> (bool, Option<String>) {
    match load {
        Some(Load::Loading) => (true, None),
        Some(Load::Failed(err)) => (false, Some(err.clone())),
        _ => (false, None),
    }
}

/// Dispatches accepted playback polls to every active [`lyra_core::play::PlaySink`]
/// from a single shared timeline.
pub(super) fn dispatch_play_sinks_slice(
    tracker: &mut lyra_core::play::PlayTracker,
    track: &Track,
    st: &PlayerStatus,
    timing: Option<(std::time::Instant, u64)>,
    sinks: &mut [&mut dyn lyra_core::play::PlaySink],
) {
    if sinks.is_empty() {
        return;
    }
    match timing {
        None => tracker.tick(track, st, sinks),
        Some((now, at_ms)) => {
            let events = tracker.observe(track, st, now, at_ms);
            if !events.is_empty() {
                for sink in sinks {
                    sink.on_play_events(track, st, at_ms, &events);
                }
            }
        }
    }
}

/// Dispatches accepted playback polls to whichever sinks are currently active
/// (Apple listening history, Last.fm scrobbler, or both) from a single shared timeline.
#[cfg(test)]
pub(super) fn dispatch_play_sinks(
    tracker: &mut lyra_core::play::PlayTracker,
    track: &Track,
    st: &PlayerStatus,
    timing: Option<(std::time::Instant, u64)>,
    history_sink: Option<&mut dyn lyra_core::play::PlaySink>,
    scrobbler: Option<&mut lyra_scrobble::Scrobbler>,
) {
    let mut sinks: Vec<&mut dyn lyra_core::play::PlaySink> = Vec::with_capacity(2);
    if let Some(sink) = history_sink {
        sinks.push(sink);
    }
    if let Some(sink) = scrobbler {
        sinks.push(sink);
    }
    dispatch_play_sinks_slice(tracker, track, st, timing, &mut sinks);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use lyra_core::{Album, PlayerState, PlayerStatus, Track};

    use super::*;
    use crate::app::{Load, Page, Panel, Saved};
    use crate::backend::Backend;
    use crate::queue::Repeat;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    #[test]
    fn card_play_loads_an_unopened_album_then_plays_it() {
        let mut app = player();
        app.toggle_shuffle();
        app.albums.clear();
        app.play_album("album-0", Start::Play);
        assert!(!app.queue.shuffle());
        assert!(app.pending_play.is_none());
        let first = app
            .albums
            .get("album-0")
            .and_then(Load::ready)
            .and_then(|a| a.tracks.first())
            .map(|t| t.id.clone())
            .expect("album loaded");
        assert_eq!(app.queue.current().map(|t| t.id.clone()), Some(first));
        assert_eq!(app.page, Page::Home, "play buttons do not navigate");
    }

    #[test]
    fn shuffle_waits_for_the_collection_without_selecting_a_track() {
        let mut app = player();
        app.albums.insert("album-0".into(), Load::Loading);
        app.play_album("album-0", Start::Shuffle);
        assert!(matches!(
            app.pending_play,
            Some(PendingPlay::Album {
                start: Start::Shuffle,
                ..
            })
        ));

        app.playlists.insert("pl-0".into(), Load::Loading);
        app.play_playlist("pl-0", Start::Shuffle);
        assert!(matches!(
            app.pending_play,
            Some(PendingPlay::Playlist {
                start: Start::Shuffle,
                ..
            })
        ));
        let playlist = lyra_core::mock::playlist(0);
        let playable = playlist
            .tracks
            .iter()
            .filter(|track| track.playable())
            .count();
        app.playlists.insert("pl-0".into(), Load::Ready(playlist));
        app.resume_pending_play();
        assert!(app.queue.shuffle());
        assert!(app.queue.current().is_some());
        app.play_playlist("pl-0", Start::Track(4));
        assert!(app.queue.shuffle());
        assert_eq!(app.queue.current().unwrap().id, app.queue.track_ids()[4]);
        assert_eq!(app.queue.remaining(), playable - 1);
        app.play_playlist("pl-0", Start::Play);
        assert!(!app.queue.shuffle());
        assert_eq!(app.queue.current().unwrap().id, app.queue.track_ids()[0]);
    }

    #[test]
    fn a_later_play_replaces_a_waiting_card_play() {
        let mut app = player();
        app.pending_play = Some(PendingPlay::Album {
            id: "album-0".into(),
            start: Start::Play,
        });
        app.play_tracks(vec![song("a", 1000)], Start::Track(0));
        assert!(app.pending_play.is_none());
    }

    fn song(id: &str, dur: u64) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: dur,
            ..Default::default()
        }
    }

    #[test]
    fn unavailable_play_requests_leave_the_active_song_alone() {
        let mut app = player();
        let blocked = Track {
            availability: lyra_core::Availability::Unavailable,
            ..song("x", 0)
        };
        app.play_last(vec![blocked.clone(), song("ok", 1000)]);
        let seq = app.play_seq;
        app.play_tracks(vec![blocked.clone()], Start::Shuffle);
        app.play_next(vec![blocked]);
        assert_eq!(app.now.as_ref().unwrap().id, "ok");
        assert_eq!(app.play_seq, seq);
        assert_eq!(
            app.toast.as_ref().unwrap().text,
            "No songs are available to play."
        );
    }

    #[test]
    fn catalog_rejection_skips_once_but_other_errors_stay_on_the_song() {
        let mut app = player();
        app.autoplay = false;
        app.queue.repeat = Repeat::One;
        app.play_tracks(vec![song("a", 1000), song("b", 1000)], Start::Play);
        let seq = app.play_seq;
        app.finish_play(seq, 0, Err(lyra_core::Error::SongUnavailable));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.toast.take().unwrap().text, "This song is unavailable.");
        assert!(!app.finish_play(seq, 0, Err(lyra_core::Error::SongUnavailable)));
        app.finish_play(app.play_seq, 0, Err(lyra_core::Error::NotFound));
        assert_eq!(app.status.state, PlayerState::Error);
        assert!(app.queue.current().unwrap().playable());
        app.finish_play(
            app.play_seq,
            0,
            Err(lyra_core::Error::Engine("output".into())),
        );
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(app.queue.current().unwrap().id, "b");
        app.finish_play(app.play_seq, 0, Err(lyra_core::Error::SongUnavailable));
        assert!(app.queue.current().is_none());
        assert!(!app.is_playing());
    }

    #[test]
    fn rejecting_the_last_song_does_not_restore_the_previous_song() {
        let mut app = player();
        app.autoplay = false;
        app.play_tracks(vec![song("a", 1000), song("b", 1000)], Start::Play);
        app.next();
        app.finish_play(app.play_seq, 0, Err(lyra_core::Error::SongUnavailable));
        assert!(app.now.is_none());
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn disconnected_output_freezes_the_playbar_and_notifies_once() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let paused = PlayerStatus {
            state: PlayerState::Paused,
            position: Duration::from_secs(8),
            duration: Duration::from_secs(180),
            disconnected_output: Some("Headphones".into()),
            ..PlayerStatus::default()
        };
        assert!(app.on_status(app.play_seq, Ok(paused.clone())));
        assert!(!app.is_playing());
        assert_eq!(app.progress.position_ms(app.clock + 5.0), 8000.0);
        assert_eq!(
            app.toast.take().unwrap().text,
            "Paused because Headphones disconnected"
        );
        app.on_status(app.play_seq, Ok(paused));
        assert!(app.toast.is_none());
        app.toggle_play();
        assert!(app.is_playing());
        assert!(app.status.disconnected_output.is_none());
        assert_eq!(app.progress.position_ms(app.clock), 8000.0);
    }

    /// Whether a windowed app holds system sleep off now. Headless (`sync`) never does.
    fn keeps_awake(app: &mut Lyra) -> bool {
        app.sync = false;
        app.sync_keep_awake();
        app.sync = true;
        app.keep_awake.held()
    }

    #[test]
    fn playing_keeps_the_computer_awake_until_paused_stopped_or_done() {
        let mut app = player();
        app.autoplay = false;
        assert!(!keeps_awake(&mut app));
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        assert!(keeps_awake(&mut app));
        app.toggle_play();
        assert!(!keeps_awake(&mut app), "paused");
        app.toggle_play();
        assert!(keeps_awake(&mut app));

        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert!(keeps_awake(&mut app), "the next song started");
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.status.state, PlayerState::Ended);
        assert!(!keeps_awake(&mut app), "end of the queue");

        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.stop_playback();
        assert!(!keeps_awake(&mut app), "stopped");

        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.sync_keep_awake();
        assert!(!app.keep_awake.held(), "headless renders never hold");
    }

    fn ended(dur: u64) -> PlayerStatus {
        PlayerStatus {
            state: PlayerState::Ended,
            position: Duration::from_millis(dur),
            duration: Duration::from_millis(dur),
            ..Default::default()
        }
    }

    #[test]
    fn natural_end_advances_and_repeat_one_replays() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");

        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.cycle_repeat();
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::One);
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Playing);
    }

    #[test]
    fn clicking_wrapped_up_next_plays_that_song() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000), song("c", 180_000)],
            Start::Track(2),
        );
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::All);
        app.jump_upcoming(0);
        assert_eq!(
            app.now.as_ref().unwrap().id,
            "a",
            "clicking the wrapped row restarted the current song"
        );
    }

    #[test]
    fn previous_on_the_first_song_seeks_instead_of_reloading() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.clock = 10.0;
        app.progress.sync(2_000.0, 180_000.0, true, app.clock);
        let seq = app.play_seq;
        app.prev();
        assert_eq!(
            app.play_seq, seq,
            "previous on the first song reloaded the session"
        );
        assert!(app.progress.position_ms(app.clock) < 1.0);

        app.clock = 20.0;
        app.progress.sync(8_000.0, 180_000.0, true, app.clock);
        app.prev();
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert!(app.progress.position_ms(app.clock) < 1.0);

        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(1),
        );
        app.clock = 1.0;
        app.progress.sync(1_000.0, 180_000.0, true, app.clock);
        app.prev();
        assert_eq!(app.now.as_ref().unwrap().id, "a");
    }

    #[test]
    fn scrubbing_back_from_the_end_resumes_there() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.status.state, PlayerState::Ended);
        app.seek_ms(40_000.0);
        assert_eq!(app.status.state, PlayerState::Playing);
        let pos = app.progress.position_ms(app.clock);
        assert!(
            (pos - 40_000.0).abs() < 1.0,
            "scrubbing back from the end left the playhead at {pos}"
        );
        assert_eq!(app.now.as_ref().unwrap().id, "a");
    }

    #[test]
    fn late_end_after_a_seek_does_not_skip() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        // The player has not answered the seek yet.
        app.defer_spawns = true;
        app.seek_ms(12_000.0);
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(
            app.now.as_ref().unwrap().id,
            "a",
            "a late end event skipped the song"
        );
        let pos = app.progress.position_ms(app.clock);
        assert!(
            (pos - 12_000.0).abs() < 1.0,
            "the late end event snapped the bar to {pos}"
        );
    }

    #[test]
    fn stop_is_not_undone_by_a_late_status() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        let seq = app.play_seq;
        app.stop_playback();
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                position: Duration::from_secs(3),
                duration: Duration::from_secs(180),
                ..Default::default()
            }),
        );
        assert_eq!(app.status.state, PlayerState::Idle);
        app.on_status(seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn volume_nudge_clamps_and_go_to_current_opens_the_album_row() {
        let mut s = player();
        s.volume = 0.98;
        s.nudge_volume(0.05);
        assert!((s.volume - 1.0).abs() < f32::EPSILON);
        s.nudge_volume(-0.25);
        assert!((s.volume - 0.75).abs() < 0.001);
        s.toggle_mute();
        assert_eq!(s.volume, 0.0);
        s.toggle_mute();
        assert!((s.volume - 0.75).abs() < 0.001);

        // The volume to go back to survives a restart, however low it is.
        let saved = |volume, unmuted_volume| {
            Lyra::new(
                Backend::mock(),
                Saved {
                    volume,
                    unmuted_volume,
                    ..Saved::default()
                },
            )
            .unmuted_volume
        };
        assert_eq!(saved(0.0, 0.01), 0.01);
        assert_eq!(saved(0.3, 0.8), 0.3);
        assert_eq!(saved(0.0, 0.0), 0.8);

        let song = Track {
            id: "t9".into(),
            title: "Nine".into(),
            album_id: Some("alb".into()),
            ..Default::default()
        };
        s.albums.insert(
            "alb".into(),
            Load::Ready(Album {
                id: "alb".into(),
                tracks: vec![
                    Track {
                        id: "t0".into(),
                        ..Default::default()
                    },
                    song.clone(),
                ],
                ..Default::default()
            }),
        );
        s.now = Some(song);
        s.page = Page::Home;
        s.fullscreen = true;
        s.open_current();
        assert_eq!(s.page, Page::Album("alb".into()));
        assert!(!s.fullscreen);
        assert_eq!(s.current_row_key().as_deref(), Some("t9-1"));
        assert!(s.reveal_current);

        let back = s.back.len();
        s.open_current();
        assert_eq!(s.back.len(), back, "already on the album, so history stays");
    }

    #[test]
    fn dragging_the_volume_is_heard_live_and_saved_on_release() {
        use rune::{Env, Runtime};
        use std::sync::Arc;

        // Always disable prefs flushing before `Lyra::drop`, even if an assertion panics.
        struct NoSave(Runtime<Lyra>);
        impl Drop for NoSave {
            fn drop(&mut self) {
                self.0.state.sync = true;
                self.0.state.prefs_save_at = None;
            }
        }

        let playback = Arc::new(lyra_core::mock::MockPlayback::default());
        let mut app = Lyra::new(
            Backend::with_playback(playback.clone()),
            Saved {
                volume: 0.8,
                unmuted_volume: 0.8,
                ..Saved::default()
            },
        );
        app.sync = true;
        app.boot();
        assert_eq!(playback.volume(), 80);

        // Run spawned playback calls inline while keeping `save_soon()` observable.
        app.sync = false;
        app.defer_spawns = true;
        app.prefs_save_at = None;

        let mut guard = NoSave(Runtime::new(
            app,
            crate::ui::view,
            (1280.0, 800.0),
            Env::default(),
        ));
        let rt = &mut guard.0;
        rt.frame(0.0);
        rt.frame(0.5);

        let r = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("vol-hit") && !e.exiting)
            .expect("volume slider missing")
            .rect;
        let y = r[1] + r[3] * 0.5;
        // The middle of the 10 pt knob at a volume.
        let at = |volume: f32| r[0] + 5.0 + (r[2] - 10.0) * volume;

        rt.pointer_move(at(0.8) + 3.0, y);
        rt.pointer_down(at(0.8) + 3.0, y);
        rt.frame(0.05);
        assert_eq!(playback.volume(), 80, "pressing the knob keeps the volume");

        for (volume, heard) in [(0.3, 30), (0.01, 1)] {
            rt.pointer_move(at(volume) + 3.0, y);
            rt.frame(0.05);
            assert_eq!(playback.volume(), heard, "heard before release");
            assert!(rt.state.prefs_save_at.is_none(), "not saved mid-drag");
        }

        rt.pointer_up(at(0.0), y);
        rt.frame(0.05);
        assert_eq!(rt.state.volume, 0.0);
        assert_eq!(playback.volume(), 0);
        assert!(rt.state.prefs_save_at.is_some(), "saved on release");
        assert!((rt.state.unmuted_volume - 0.8).abs() < 1e-6);

        rt.pointer_down(at(0.6), y);
        rt.frame(0.05);
        assert_eq!(playback.volume(), 60, "a press on the track goes there");
        rt.pointer_up(at(0.6), y);
    }

    #[test]
    fn escape_closes_the_fullscreen_panel_before_now_playing() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.fullscreen = true;
        s.fs_panel = Panel::Queue;
        assert!(s.escape_key());
        assert!(s.fullscreen);
        assert_eq!(s.fs_panel, Panel::None);
        assert!(s.escape_key());
        assert!(!s.fullscreen);

        s.fullscreen = true;
        s.fs_panel = Panel::Lyrics;
        assert!(s.escape_key());
        assert_eq!(s.fs_panel, Panel::None);
        assert!(s.fullscreen);

        s.fullscreen = false;
        s.sidebar_overlay = true;
        s.panel = Panel::Lyrics;
        assert!(s.escape_key());
        assert!(!s.sidebar_overlay);
        assert_eq!(s.panel, Panel::Lyrics);
        assert!(s.escape_key());
        assert_eq!(s.panel, Panel::None);
        assert!(!s.escape_key());
    }

    #[test]
    fn pause_and_seek_during_load_survive_the_session_opening() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        assert_eq!(app.status.state, PlayerState::Loading);
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Paused);
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        assert_eq!(
            app.status.state,
            PlayerState::Paused,
            "pause during load was undone when the session opened"
        );

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.seek_ms(8_000.0);
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        assert_eq!(app.status.state, PlayerState::Playing);
        let pos = app.progress.position_ms(app.clock);
        assert!(
            (pos - 8_000.0).abs() < 1.0,
            "a seek during load was discarded, playhead at {pos}"
        );
    }

    #[test]
    fn paused_scrub_to_the_end_does_not_skip() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Paused);
        app.seek_ms(180_000.0);
        let st = app.be.playback.status().unwrap();
        assert_eq!(
            st.state,
            PlayerState::Paused,
            "scrubbing to the end while paused ended the transport"
        );
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Paused);
    }

    fn polled(state: PlayerState, position_ms: u64) -> PlayerStatus {
        PlayerStatus {
            state,
            position: Duration::from_millis(position_ms),
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    #[test]
    fn a_failed_seek_is_reported_and_play_resumes_there() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.defer_spawns = true;
        app.seek_ms(60_000.0);
        app.status.state = PlayerState::Loading;
        let down = || lyra_core::Error::Network("down".into());
        // Only the newest seek counts.
        let (play, seek) = (app.play_seq, app.seek_seq);
        assert!(!app.seek_failed(play, seek - 1, down(), None));
        assert_eq!(app.status.state, PlayerState::Loading);
        assert!(app.seek_failed(play, seek, down(), None));
        assert_eq!(app.status.state, PlayerState::Error);
        assert!(app.toast.is_some());
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Loading);
        assert_eq!(app.status.position, Duration::from_secs(60));
    }

    #[test]
    fn a_stream_that_dies_mid_song_continues_where_it_stopped() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.on_status(app.play_seq, Ok(polled(PlayerState::Playing, 90_000)));
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 90_000)));
        assert_eq!(app.status.state, PlayerState::Playing, "it was given up on");
        assert_eq!(app.status.position, Duration::from_secs(90));
        // A paused song must not start by itself.
        app.toggle_play();
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 170_000)));
        assert_eq!(app.status.state, PlayerState::Error);
        app.toggle_play();
        app.seek_ms(90_000.0);
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 90_000)));
        assert_eq!(app.status.state, PlayerState::Playing, "after a seek back");
        // Failing again at the same place is not repeated forever.
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 91_000)));
        assert_eq!(app.status.state, PlayerState::Error);
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(app.status.position, Duration::from_secs(91));
    }

    fn failed(why: Failure, position_ms: u64) -> PlayerStatus {
        PlayerStatus {
            failure: Some(why),
            ..polled(PlayerState::Error, position_ms)
        }
    }

    #[test]
    fn a_song_that_keeps_failing_is_reported_and_the_queue_goes_on() {
        let mut app = player();
        app.autoplay = false;
        let songs = ["a", "b", "c", "d"].map(|id| song(id, 180_000));
        app.play_tracks(songs.to_vec(), Start::Track(0));
        let broken = || Failure::Other("the song is damaged".into());
        let fail_twice = |app: &mut Lyra, ms| {
            app.on_status(app.play_seq, Ok(failed(broken(), ms)));
            assert!(app.toast.is_none(), "the second chance is silent");
            app.on_status(app.play_seq, Ok(failed(broken(), ms)));
        };
        fail_twice(&mut app, 90_000);
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert!(app.is_playing());
        assert_eq!(
            app.toast.take().unwrap().text,
            "Could not play \"a\": the song is damaged"
        );
        app.on_status(app.play_seq, Ok(polled(PlayerState::Playing, 20_000)));
        fail_twice(&mut app, 20_000);
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        app.toast = None;
        // When the next one fails at once too, it is not about the song.
        fail_twice(&mut app, 0);
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        assert_eq!(app.status.state, PlayerState::Error);
        assert!(app.toast.is_some());
    }

    #[test]
    fn a_lost_connection_is_reported_and_keeps_the_place() {
        let mut app = player();
        let songs = ["a", "b"].map(|id| song(id, 180_000));
        app.play_tracks(songs.to_vec(), Start::Track(0));
        app.on_status(app.play_seq, Ok(failed(Failure::Connection, 90_000)));
        app.on_status(app.play_seq, Ok(failed(Failure::Connection, 90_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Error);
        assert!(app.toast.take().unwrap().text.contains("connection"));
        app.toggle_play();
        assert_eq!(app.status.position, Duration::from_secs(90));
    }

    #[test]
    fn a_song_reached_without_a_gap_gets_its_own_second_chance() {
        let mut app = player();
        app.autoplay = false;
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        let poll = |state, id: &str, seq, ms| PlayerStatus {
            track_id: Some(id.into()),
            transition_seq: seq,
            ..polled(state, ms)
        };
        app.on_status(app.play_seq, Ok(poll(PlayerState::Playing, "a", 0, 90_000)));
        app.on_status(app.play_seq, Ok(poll(PlayerState::Error, "a", 0, 90_000)));
        app.on_status(app.play_seq, Ok(poll(PlayerState::Playing, "a", 0, 91_000)));
        app.on_status(app.play_seq, Ok(poll(PlayerState::Playing, "b", 1, 1_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        app.on_status(app.play_seq, Ok(poll(PlayerState::Error, "b", 1, 40_000)));
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(app.status.position, Duration::from_secs(40));
    }

    #[test]
    fn stop_also_cancels_songs_a_remote_is_waiting_for() {
        let mut app = player();
        app.defer_spawns = true;
        app.play_tracks_from_control(vec!["170000000000".into()], 0);
        app.stop_playback();
        for done in std::mem::take(&mut app.deferred_spawns) {
            done(&mut app);
        }
        assert!(app.now.is_none(), "music started after Stop");
    }

    #[test]
    fn a_remote_song_apple_does_not_have_starts_the_next_one() {
        let mut app = player();
        let ids = ["170000000000", "gone", "170000000001"];
        app.play_tracks_from_control(ids.map(String::from).to_vec(), 1);
        assert_eq!(app.now.as_ref().unwrap().id, "170000000001");
        assert_eq!(app.queue.track_ids().len(), 2);
    }

    #[test]
    fn stop_also_cancels_an_album_that_is_still_loading() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.sync = false;
        app.play_album("album-0", Start::Play);
        assert!(app.pending_play.is_some());
        app.stop_playback();
        assert!(app.pending_play.is_none());
        app.sync = true;
        app.seek_ms(60_000.0);
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn repeated_status_failures_stop_the_transport() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        assert_eq!(app.status.state, PlayerState::Playing);
        let seq = app.play_seq;
        let down = || Err(lyra_core::Error::Network("down".into()));
        app.on_status(seq, down());
        app.on_status(seq, down());
        assert_eq!(app.status.state, PlayerState::Playing);
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                position: Duration::from_secs(2),
                duration: Duration::from_secs(180),
                ..Default::default()
            }),
        );
        app.on_status(seq, down());
        assert_eq!(
            app.status.state,
            PlayerState::Playing,
            "one failure after a good poll stopped playback"
        );
        app.on_status(seq, down());
        app.on_status(seq, down());
        assert_eq!(app.status.state, PlayerState::Error);
    }

    #[test]
    fn paused_skips_polls_loading_keeps_polling_and_play_artist_top_songs_works() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.toggle_play();
        app.sync = false;
        let mut tx = Tx::default();
        assert!(!app.tick(10.0, &mut tx));
        assert!(!app.status_in_flight, "paused tick must not poll status");
        assert!(app.playing_wake(10.0, 1.0).is_none());

        // One-shot end_waker signals must still poll while paused (e.g. Bluetooth disconnect).
        app.status_wake = true;
        assert!(!app.tick(10.0, &mut tx));
        assert!(!app.status_wake, "end_waker flag should be consumed");
        assert!(
            app.status_in_flight,
            "end_waker must dispatch one-shot status poll while paused"
        );

        // Loading state (during seeks, output switches, or slow startups) must keep polling
        // so the UI transitions back to Playing instead of freezing in Loading.
        app.status_in_flight = false;
        app.status.state = PlayerState::Loading;
        app.last_status = 10.0;
        assert!(app.playing_wake(10.0, 0.25).is_some());
        assert!(!app.tick(10.3, &mut tx));
        assert!(
            app.status_in_flight,
            "loading state must keep polling status to observe Playing"
        );

        app.sync = true;
        app.load_artist("artist-0");
        app.play_artist_top_songs("artist-0", false, Start::Play);
        assert!(app.now.is_some());
    }

    #[test]
    fn hidden_window_defers_render_timers_while_keeping_status_polling() {
        use rune::{Env, Runtime};
        struct NoSave(Runtime<Lyra>);
        impl Drop for NoSave {
            fn drop(&mut self) {
                self.0.state.sync = true;
                self.0.state.prefs_save_at = None;
            }
        }

        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let seq = app.play_seq;
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                duration: Duration::from_secs(180),
                track_id: Some("a".into()),
                ..Default::default()
            }),
        );
        app.status_in_flight = true;
        app.sync = false;
        app.be.mock = false; // 1 s status polls instead of mock's 0.25 s
        app.last_status = 0.0;
        app.settings.installing = true;
        app.lyrics_prep.set(true);
        app.set_window_visible(false, &mut Tx::default());

        let mut rt = NoSave(Runtime::new(
            app,
            |_, _| rune::el(),
            (500.0, 400.0),
            Env::default(),
        ));
        rt.0.poll = Some(|s, t, tx| s.tick(t, tx));
        rt.0.frame(0.0);
        assert!(
            rt.0.state.lyrics_prep.get(),
            "hidden window defers lyric layout work"
        );
        let wait = rt.0.next_wake().expect("status poll wake remains armed");
        assert!(
            wait >= Duration::from_millis(900) && wait <= Duration::from_millis(1100),
            "hidden wake must be the 1 s status poll, not the 16/150/500 ms render timers: {wait:?}"
        );

        rt.0.state.set_window_visible(true, &mut Tx::default());
        rt.0.frame(0.0);
        assert!(
            !rt.0.state.lyrics_prep.get(),
            "visible window resumes lyric layout work"
        );
        let wait =
            rt.0.next_wake()
                .expect("visible setup progress redraw wake armed");
        assert!(
            wait <= Duration::from_millis(200),
            "visible setup redraw resumes at 150 ms: {wait:?}"
        );
    }

    #[test]
    fn hidden_window_still_dispatches_status_polls() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let seq = app.play_seq;
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                duration: Duration::from_secs(180),
                track_id: Some("a".into()),
                ..Default::default()
            }),
        );
        app.sync = false;
        app.status_in_flight = false;
        app.status_wake = true;
        app.dirty = false;
        let mut tx = Tx::default();
        app.set_window_visible(false, &mut tx);
        assert!(!app.tick(10.0, &mut tx));
        assert!(
            app.status_in_flight && !app.status_wake,
            "hidden window must still dispatch the one-shot status poll"
        );
        assert!(
            app.recommendations.loading,
            "hidden tick must still start the overdue autoplay retry in the background"
        );
        assert!(
            !app.dirty,
            "background autoplay retry must not request a visual repaint while hidden"
        );
        // A following hidden tick keeps polling without asking for any visual change.
        let mut tx = Tx::default();
        assert!(!app.tick(10.0, &mut tx));
        assert!(
            app.status_in_flight && !app.dirty,
            "background polling stays active with no hidden repaint request"
        );
        app.sync = true;
    }

    fn player_with_pending_autoplay_retry() -> Lyra {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let seq = app.play_seq;
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                duration: Duration::from_secs(180),
                track_id: Some("a".into()),
                ..Default::default()
            }),
        );
        app.sync = false;
        app
    }

    #[test]
    fn hidden_window_keeps_autoplay_retry_alive_with_status_polling() {
        let mut app = player_with_pending_autoplay_retry();
        app.status_in_flight = false;
        app.status_wake = true;
        let mut tx = Tx::default();
        app.set_window_visible(false, &mut tx);
        app.tick(10.0, &mut tx);
        assert!(
            app.status_in_flight && !app.status_wake,
            "hidden window still dispatches status polling"
        );
        assert!(
            app.recommendations.loading,
            "hiding the window must not stop background AutoPlay retry"
        );
        app.sync = true;
    }

    #[test]
    fn hidden_window_keeps_background_retry_timer_without_visual_timers() {
        use rune::{Env, Runtime};
        struct NoSave(Runtime<Lyra>);
        impl Drop for NoSave {
            fn drop(&mut self) {
                self.0.state.sync = true;
                self.0.state.prefs_save_at = None;
            }
        }
        let mut app = player_with_pending_autoplay_retry();
        app.be.mock = false; // status poll every 1 s
        app.status_in_flight = true;
        app.last_status = 4.8;
        app.settings.installing = true;
        app.lyrics_prep.set(true);
        app.show_info_toast("hidden");
        app.set_window_visible(false, &mut Tx::default());

        let mut rt = NoSave(Runtime::new(
            app,
            |_, _| rune::el(),
            (500.0, 400.0),
            Env::default(),
        ));
        rt.0.poll = Some(|s, t, tx| s.tick(t, tx));
        rt.0.frame(4.8);
        let wait = rt.0.next_wake().expect("background wake remains armed");
        assert!(
            wait >= Duration::from_millis(190) && wait <= Duration::from_millis(210),
            "hidden window must keep the 0.2 s autoplay retry wake and omit the 16/150 ms visual timers: {wait:?}"
        );
    }

    #[test]
    fn hidden_window_pauses_toast_and_fullscreen_timers_until_shown() {
        use rune::{Env, Runtime};

        let mut app = player();
        app.fullscreen = true;
        app.fullscreen_was_open = true;
        app.fullscreen_covered = false;
        app.fullscreen_landed = false;
        app.fullscreen_fallback_at = 0.5;
        app.fullscreen_detail_at = Some(0.4);
        app.show_info_toast("hello");
        app.set_window_visible(false, &mut Tx::default());

        let mut rt = Runtime::new(app, |_, _| rune::el(), (500.0, 400.0), Env::default());
        rt.poll = Some(|s, t, tx| s.tick(t, tx));
        rt.frame(0.0);
        assert_eq!(
            rt.next_wake(),
            None,
            "hidden visual timers schedule nothing"
        );
        assert!(rt.state.toast.is_some(), "toast expiry paused while hidden");
        assert_eq!(
            rt.state.fullscreen_fallback_at, 0.5,
            "fullscreen fallback paused while hidden"
        );
        assert_eq!(rt.state.fullscreen_detail_at, Some(0.4));

        // Showing past the deadlines settles them on the first visible poll and re-arms toast.
        rt.state.set_window_visible(true, &mut Tx::default());
        rt.frame(0.6);
        assert_eq!(rt.state.fullscreen_fallback_at, 0.0);
        assert!(rt.state.fullscreen_covered);
        assert!(rt.state.fullscreen_landed);
        assert_eq!(rt.state.fullscreen_detail_at, None);
        assert!(rt.state.toast.is_some());
        let wait = rt.next_wake().expect("toast deadline re-armed when shown");
        assert!(
            wait > Duration::from_secs(1),
            "visible wake is the remaining toast time: {wait:?}"
        );

        rt.frame(2.1);
        assert!(
            rt.state.toast.is_none(),
            "overdue toast clears once visible"
        );
    }

    #[test]
    fn hidden_window_keeps_scroll_reveal_pending_until_shown() {
        let mut app = player();
        app.reveal_current = true;
        let mut tx = Tx::default();
        app.set_window_visible(false, &mut tx);
        assert!(!app.follow_current_row(&mut tx));
        assert!(
            app.reveal_current,
            "hidden window must keep the pending row reveal"
        );
    }

    #[test]
    fn backend_seamless_transition_advances_queue_without_restarting_stream() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        struct SpyPlayback {
            inner: lyra_core::mock::MockPlayback,
            play_calls: AtomicUsize,
            prefetched: Mutex<Vec<Vec<String>>>,
        }

        impl lyra_core::Playback for SpyPlayback {
            fn play(
                &self,
                track: &Track,
                pref: lyra_core::PlaybackPref,
                start_ms: u64,
            ) -> lyra_core::Result<StreamQuality> {
                self.play_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.play(track, pref, start_ms)
            }
            fn pause(&self) -> lyra_core::Result<()> {
                self.inner.pause()
            }
            fn resume(&self) -> lyra_core::Result<()> {
                self.inner.resume()
            }
            fn stop(&self) -> lyra_core::Result<()> {
                self.inner.stop()
            }
            fn seek(&self, ms: u64) -> lyra_core::Result<()> {
                self.inner.seek(ms)
            }
            fn set_volume(&self, vol: u8) -> lyra_core::Result<()> {
                self.inner.set_volume(vol)
            }
            fn status(&self) -> lyra_core::Result<PlayerStatus> {
                self.inner.status()
            }
            fn prefetch(
                &self,
                upcoming: &[Track],
                pref: lyra_core::PlaybackPref,
            ) -> lyra_core::Result<()> {
                self.prefetched
                    .lock()
                    .unwrap()
                    .push(upcoming.iter().map(|t| t.id.clone()).collect());
                self.inner.prefetch(upcoming, pref)
            }
            fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
                self.inner.lossless_status()
            }
            fn drm_sign_in(&self, a: &str, p: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_sign_in(a, p)
            }
            fn drm_submit_code(&self, c: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_submit_code(c)
            }
            fn drm_sign_out(&self) -> lyra_core::Result<()> {
                self.inner.drm_sign_out()
            }
            fn set_credentials(&self, c: &lyra_core::Credentials) -> lyra_core::Result<()> {
                self.inner.set_credentials(c)
            }
        }

        let spy = Arc::new(SpyPlayback {
            inner: lyra_core::mock::MockPlayback::default(),
            play_calls: AtomicUsize::new(0),
            prefetched: Mutex::new(Vec::new()),
        });
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        app.play_tracks(
            vec![song("a", 180_000), song("b", 210_000), song("c", 195_000)],
            Start::Track(0),
        );
        assert_eq!(spy.play_calls.load(Ordering::SeqCst), 1);
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        let seq = app.play_seq;

        // Unknown track_id does not disturb queue.
        let unknown = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_secs(5),
            duration: Duration::from_secs(180),
            track_id: Some("unrelated".into()),
            ..Default::default()
        };
        app.on_status(seq, Ok(unknown));
        assert_eq!(app.now.as_ref().unwrap().id, "a");

        // Backend transitions seamlessly to Track B while Playing.
        let hi_res = StreamQuality {
            codec: "alac".into(),
            sample_rate: Some(96_000),
            bit_depth: Some(24),
            channels: Some(2),
            ..Default::default()
        };
        let flipped = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(350),
            duration: Duration::from_millis(210_000),
            quality: Some(hi_res.clone()),
            track_id: Some("b".into()),
            disconnected_output: None,
            ..Default::default()
        };
        assert!(app.on_status(seq, Ok(flipped)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(
            spy.play_calls.load(Ordering::SeqCst),
            1,
            "seamless backend transition must not call play() again"
        );
        assert_eq!(app.play_seq, seq);
        assert_eq!(app.quality.as_ref(), Some(&hi_res));
        assert!((app.progress.position_ms(app.clock) - 350.0).abs() < 1.0);
        assert!((app.progress.duration_ms() - 210_000.0).abs() < 1.0);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["c".to_string()]),
            "prefetch must immediately queue Track C after seamless flip to B"
        );

        // Fallback Ended still advances to Track C and calls play().
        assert!(app.on_status(app.play_seq, Ok(ended(210_000))));
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        assert_eq!(spy.play_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn play_stats_sink_records_plays_even_when_history_and_lastfm_are_disabled() {
        let mut app = player();
        app.listening_history = false;
        app.lastfm.enabled = false;
        let track = Track {
            id: "local-track-1".into(),
            title: "Signal".into(),
            artist: "Neon Tides".into(),
            duration_ms: 180_000,
            in_library: true,
            ..Track::default()
        };
        let baseline = app.play_stats.baseline_unix();
        app.play_stats.note_added_to_library(&track, baseline + 10);
        assert!(app.play_stats.is_unplayed(&track));
        app.now = Some(track.clone());

        let base = std::time::Instant::now();
        let unix_ms = (baseline + 60) * 1_000;
        let st = |secs| PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_secs(secs),
            duration: Duration::from_secs(180),
            ..Default::default()
        };
        assert!(!app.tick_play_sinks_at(&st(0), base, unix_ms));
        assert!(app.play_stats.is_unplayed(&track));
        assert!(app.tick_play_sinks_at(&st(30), base + Duration::from_secs(30), unix_ms + 30_000,));
        assert!(!app.play_stats.is_unplayed(&track));
        assert_eq!(app.play_stats.play_count(&track), 1);
    }

    #[test]
    fn track_station_play_next_and_play_last_update_prefetch_and_keep_station_disabled_controls() {
        use std::sync::{Arc, Mutex};

        struct PrefetchSpy {
            inner: lyra_core::mock::MockPlayback,
            prefetched: Mutex<Vec<Vec<String>>>,
        }

        impl lyra_core::Playback for PrefetchSpy {
            fn play(
                &self,
                track: &Track,
                pref: lyra_core::PlaybackPref,
                start_ms: u64,
            ) -> lyra_core::Result<StreamQuality> {
                self.inner.play(track, pref, start_ms)
            }
            fn pause(&self) -> lyra_core::Result<()> {
                self.inner.pause()
            }
            fn resume(&self) -> lyra_core::Result<()> {
                self.inner.resume()
            }
            fn stop(&self) -> lyra_core::Result<()> {
                self.inner.stop()
            }
            fn seek(&self, ms: u64) -> lyra_core::Result<()> {
                self.inner.seek(ms)
            }
            fn set_volume(&self, vol: u8) -> lyra_core::Result<()> {
                self.inner.set_volume(vol)
            }
            fn status(&self) -> lyra_core::Result<PlayerStatus> {
                self.inner.status()
            }
            fn prefetch(
                &self,
                upcoming: &[Track],
                pref: lyra_core::PlaybackPref,
            ) -> lyra_core::Result<()> {
                self.prefetched
                    .lock()
                    .unwrap()
                    .push(upcoming.iter().map(|t| t.id.clone()).collect());
                self.inner.prefetch(upcoming, pref)
            }
            fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
                self.inner.lossless_status()
            }
            fn drm_sign_in(&self, a: &str, p: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_sign_in(a, p)
            }
            fn drm_submit_code(&self, c: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_submit_code(c)
            }
            fn drm_sign_out(&self) -> lyra_core::Result<()> {
                self.inner.drm_sign_out()
            }
            fn set_credentials(&self, c: &lyra_core::Credentials) -> lyra_core::Result<()> {
                self.inner.set_credentials(c)
            }
        }

        let spy = Arc::new(PrefetchSpy {
            inner: lyra_core::mock::MockPlayback::default(),
            prefetched: Mutex::new(Vec::new()),
        });
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;

        app.play_station("ra.pop");
        let current_id = app.now.as_ref().unwrap().id.clone();
        let station_after: Vec<String> = app.queue.upcoming(2).into_iter().map(|t| t.id).collect();
        assert_eq!(station_after.len(), 2);

        app.play_next(vec![song("u1", 180_000)]);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["u1".to_string(), station_after[0].clone()]),
            "Play Next on a track station must update prebuffer immediately"
        );

        app.play_last(vec![song("u2", 180_000)]);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["u1".to_string(), "u2".to_string()]),
            "Play Last on a track station must insert after prior user-queued songs and update prebuffer"
        );

        app.play_next(vec![song("u3", 180_000)]);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["u3".to_string(), "u1".to_string()]),
        );

        // Shuffle, Repeat, and direct jump stay disabled on track stations.
        app.toggle_shuffle();
        app.cycle_repeat();
        app.jump_upcoming(0);
        assert!(!app.queue.shuffle());
        assert_eq!(app.repeat(), Repeat::Off);
        assert_eq!(app.now.as_ref().unwrap().id, current_id);

        // Advancing plays [u3, u1, u2] and transitions back into station tracks.
        for expected in ["u3", "u1", "u2", station_after[0].as_str()] {
            app.next();
            assert_eq!(app.now.as_ref().unwrap().id, expected);
            assert!(app.queue.is_track_station());
        }

        // Clear queue on a track station clears only the user-queued slice, leaving station tracks.
        app.play_next(vec![song("u4", 180_000)]);
        app.play_last(vec![song("u5", 180_000)]);
        assert_eq!(app.queue.station_user_queued(), 2);
        let station_before = app.queue.station_remaining();
        app.clear_queue();
        assert_eq!(app.queue.station_user_queued(), 0);
        assert_eq!(app.queue.station_remaining(), station_before);
        assert!(app.queue.is_track_station());

        // Clicking a live stream station shows a toast and leaves current playback undisturbed.
        let now_before = app.now.clone();
        app.play_station("ra.am1");
        assert!(app.queue.is_track_station());
        assert_eq!(app.now, now_before);
        assert_eq!(
            app.toast.as_ref().map(|t| t.text.as_str()),
            Some(crate::i18n::text(crate::station::LIVE_NOTICE))
        );
    }

    #[derive(Clone)]
    struct PlayRequest(u64, Track, lyra_core::PlaybackPref, u64, bool);

    #[derive(Default)]
    struct TransitionSpyPlayback {
        inner: lyra_core::mock::MockPlayback,
        play_calls: std::sync::Mutex<Vec<String>>,
        seek_calls: std::sync::Mutex<Vec<u64>>,
        /// How often Play went on with a song.
        resumed: std::sync::atomic::AtomicUsize,
        /// How many songs had started each time the outputs were listed.
        listed: std::sync::Mutex<Vec<usize>>,
        /// How many of the songs the user started.
        chosen: std::sync::atomic::AtomicUsize,
        stop_calls: std::sync::atomic::AtomicUsize,
        superseded: std::sync::Mutex<Vec<u64>>,
        wanted_paused: std::sync::Mutex<Vec<bool>>,
        play_requests: std::sync::Mutex<Vec<PlayRequest>>,
        prefetched: std::sync::Mutex<Vec<Vec<String>>>,
        /// What a poll reads instead of the mock's own status.
        status: std::sync::Mutex<Option<PlayerStatus>>,
    }

    impl lyra_core::Playback for TransitionSpyPlayback {
        fn supersede_before(&self, seq: u64) {
            self.superseded.lock().unwrap().push(seq);
        }
        fn want_paused(&self, paused: bool) -> u64 {
            let mut wanted = self.wanted_paused.lock().unwrap();
            wanted.push(paused);
            wanted.len() as u64
        }
        fn play(
            &self,
            track: &Track,
            pref: lyra_core::PlaybackPref,
            start_ms: u64,
        ) -> lyra_core::Result<StreamQuality> {
            self.play_calls.lock().unwrap().push(track.id.clone());
            self.inner.play(track, pref, start_ms)
        }
        fn play_for(
            &self,
            seq: u64,
            track: &Track,
            pref: lyra_core::PlaybackPref,
            start_ms: u64,
            chosen: bool,
        ) -> lyra_core::Result<StreamQuality> {
            self.play_requests.lock().unwrap().push(PlayRequest(
                seq,
                track.clone(),
                pref,
                start_ms,
                chosen,
            ));
            if chosen {
                self.play_chosen(track, pref, start_ms)
            } else {
                self.play(track, pref, start_ms)
            }
        }
        fn pause(&self) -> lyra_core::Result<()> {
            self.inner.pause()
        }
        fn resume(&self) -> lyra_core::Result<()> {
            self.inner.resume()
        }
        fn stop(&self) -> lyra_core::Result<()> {
            self.stop_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.stop()
        }
        fn seek(&self, ms: u64) -> lyra_core::Result<()> {
            self.seek_calls.lock().unwrap().push(ms);
            // Like the real player, one that failed on bit-perfect output does not seek.
            if let Some(Failure::Other(why)) = self
                .status
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|st| st.failure.clone())
            {
                return Err(lyra_core::Error::Engine(why));
            }
            self.inner.seek(ms)
        }
        fn set_volume(&self, vol: u8) -> lyra_core::Result<()> {
            self.inner.set_volume(vol)
        }
        fn set_output_device(&self, device_id: &str) -> lyra_core::Result<()> {
            self.inner.set_output_device(device_id)
        }
        fn output_devices(&self) -> lyra_core::Result<Vec<lyra_core::AudioOutputDevice>> {
            let songs = self.play_calls.lock().unwrap().len();
            self.listed.lock().unwrap().push(songs);
            self.inner.output_devices()
        }
        fn resume_for(&self, _: u64, chosen: bool) -> lyra_core::Result<()> {
            self.resumed
                .fetch_add(usize::from(chosen), std::sync::atomic::Ordering::SeqCst);
            self.resume()
        }
        fn play_chosen(
            &self,
            track: &Track,
            pref: lyra_core::PlaybackPref,
            start_ms: u64,
        ) -> lyra_core::Result<StreamQuality> {
            self.chosen
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.play(track, pref, start_ms)
        }
        fn status(&self) -> lyra_core::Result<PlayerStatus> {
            match &*self.status.lock().unwrap() {
                Some(status) => Ok(status.clone()),
                None => self.inner.status(),
            }
        }
        fn prefetch(
            &self,
            upcoming: &[Track],
            pref: lyra_core::PlaybackPref,
        ) -> lyra_core::Result<()> {
            self.prefetched
                .lock()
                .unwrap()
                .push(upcoming.iter().map(|t| t.id.clone()).collect());
            self.inner.prefetch(upcoming, pref)
        }
        fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
            self.inner.lossless_status()
        }
        fn drm_sign_in(&self, a: &str, p: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_sign_in(a, p)
        }
        fn drm_submit_code(&self, c: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_submit_code(c)
        }
        fn drm_sign_out(&self) -> lyra_core::Result<()> {
            self.inner.drm_sign_out()
        }
        fn set_credentials(&self, c: &lyra_core::Credentials) -> lyra_core::Result<()> {
            self.inner.set_credentials(c)
        }
    }

    #[test]
    fn repeat_one_passes_empty_prefetch_and_never_lets_next_track_hijack_or_loop() {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000)],
            Start::Track(0),
        );
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["b".to_string()])
        );

        // Turn on Repeat One: prefetch must immediately clear to empty (`&[]`).
        app.cycle_repeat();
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::One);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(Vec::<String>::new()),
            "Repeat One must send an empty prefetch slice so B never plays seamlessly"
        );

        // Natural end replays A cleanly and keeps prefetch empty.
        let seq = app.play_seq;
        assert!(app.on_status(seq, Ok(ended(180_000))));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.queue.current().unwrap().id, "a");
        assert_eq!(
            spy.play_calls.lock().unwrap().as_slice(),
            &["a".to_string(), "a".to_string()]
        );
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(Vec::<String>::new())
        );

        // Even if Repeat One was enabled AFTER B was already prefetched and the engine
        // already flipped to B before `&[]` arrived, on_status must force play(A) instead
        // of leaving B playing or entering an infinite 1s re-accept loop!
        let mut app2 = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app2.sync = true;
        app2.autoplay = false;
        spy.play_calls.lock().unwrap().clear();
        app2.play_tracks(
            vec![song("a", 180_000), song("b", 200_000)],
            Start::Track(0),
        );
        app2.cycle_repeat();
        app2.cycle_repeat();
        assert_eq!(app2.repeat(), Repeat::One);
        let old_seq = app2.play_seq;
        let engine_jumped_to_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(200),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            transition_seq: 1,
            ..Default::default()
        };
        assert!(app2.on_status(old_seq, Ok(engine_jumped_to_b.clone())));
        assert_eq!(app2.now.as_ref().unwrap().id, "a");
        assert_ne!(
            app2.play_seq, old_seq,
            "forced replay of A must bump play_seq"
        );
        assert_eq!(
            spy.play_calls.lock().unwrap().as_slice(),
            &["a".to_string(), "a".to_string()]
        );
        // Any late poll from the old session is dropped cleanly.
        assert!(!app2.on_status(old_seq, Ok(engine_jumped_to_b)));
    }

    #[test]
    fn consecutive_identical_track_ids_advance_cleanly_to_following_track() {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        // Queue [A, A, B]: on index 0 (A), next is also A -> prefetch must be empty.
        app.play_tracks(
            vec![song("a", 180_000), song("a", 180_000), song("b", 210_000)],
            Start::Track(0),
        );
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(Vec::<String>::new()),
            "consecutive identical track IDs must send empty prefetch"
        );

        // First A ends -> advances to second A and NOW prefetches [B].
        assert!(app.on_status(app.play_seq, Ok(ended(180_000))));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.queue.remaining(), 1);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["b".to_string()])
        );

        // Second A transitions seamlessly to B -> advances cleanly to B!
        let to_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(120),
            duration: Duration::from_millis(210_000),
            track_id: Some("b".into()),
            transition_seq: 1,
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(to_b)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.remaining(), 0);

        // Also verify transition_seq establishes its baseline on the first Playing poll
        // (even when the engine counter is already > 0 from prior session transitions) and
        // detects a genuine engine-reported A -> A advance only when the counter subsequently rises.
        let mut app2 = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app2.sync = true;
        app2.autoplay = false;
        app2.play_tracks(
            vec![song("a", 180_000), song("a", 180_000), song("b", 210_000)],
            Start::Track(0),
        );
        assert_eq!(app2.queue.remaining(), 2);
        // First Playing poll arrives with a non-zero engine counter (e.g. 3 from earlier plays):
        // must establish baseline without skipping the second A!
        let baseline_a = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(100),
            duration: Duration::from_millis(180_000),
            track_id: Some("a".into()),
            transition_seq: 3,
            ..Default::default()
        };
        app2.on_status(app2.play_seq, Ok(baseline_a));
        assert_eq!(
            app2.queue.remaining(),
            2,
            "first poll with non-zero transition_seq must establish baseline, not advance"
        );
        // Next poll advances transition_seq from 3 -> 4: genuine A -> A seamless transition!
        let a_to_a = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(100),
            duration: Duration::from_millis(180_000),
            track_id: Some("a".into()),
            transition_seq: 4,
            ..Default::default()
        };
        assert!(app2.on_status(app2.play_seq, Ok(a_to_a.clone())));
        assert_eq!(app2.queue.remaining(), 1);
        // Repeating the same transition_seq must NOT advance a second time!
        app2.on_status(app2.play_seq, Ok(a_to_a));
        assert_eq!(app2.queue.remaining(), 1);
    }

    #[test]
    fn late_queue_edit_before_transition_adopts_or_restarts_without_desync() {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        // Case 1: Play Next [X] after engine already committed to prefetched B.
        // Adopting B keeps UI in sync with B and preserves X right after B!
        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000), song("c", 190_000)],
            Start::Track(0),
        );
        app.play_next(vec![song("x", 170_000)]);
        assert_eq!(
            app.queue
                .upcoming(3)
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec!["x", "b", "c"]
        );
        let plays_before = spy.play_calls.lock().unwrap().len();
        let engine_on_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(250),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            transition_seq: 1,
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(engine_on_b)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(
            spy.play_calls.lock().unwrap().len(),
            plays_before,
            "adopting queued B must not restart the stream"
        );
        assert_eq!(
            app.queue
                .upcoming(2)
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec!["x", "c"],
            "Play Next track X must remain next after adopted B"
        );

        // Case 2: Remove B after engine already committed to prefetched B -> forces play(C).
        spy.play_calls.lock().unwrap().clear();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000), song("c", 190_000)],
            Start::Track(0),
        );
        app.edit_queue(0, "b", QueueEdit::Remove);
        assert_eq!(
            app.queue
                .upcoming(2)
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec!["c"]
        );
        let engine_on_removed_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(300),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(engine_on_removed_b)));
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        assert_eq!(app.queue.current().unwrap().id, "c");
        assert_eq!(
            spy.play_calls.lock().unwrap().as_slice(),
            &["a".to_string(), "c".to_string()]
        );

        // Case 3: Clear queue after engine already committed to B -> stops runaway B cleanly.
        let stops_before = spy.stop_calls.load(std::sync::atomic::Ordering::SeqCst);
        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000)],
            Start::Track(0),
        );
        app.clear_queue();
        let engine_on_cleared_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(150),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(engine_on_cleared_b)));
        assert_eq!(app.status.state, PlayerState::Ended);
        assert_eq!(
            spy.stop_calls.load(std::sync::atomic::Ordering::SeqCst),
            stops_before + 1
        );
    }

    /// `a` near its end with `b` and `c` queued, on an engine that has crossed songs before.
    fn ending_song(bit_perfect: bool) -> (Lyra, std::sync::Arc<TransitionSpyPlayback>) {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;
        app.bit_perfect = bit_perfect;
        app.play_tracks(
            vec![song("a", 180_000), song("b", 210_000), song("c", 195_000)],
            Start::Track(0),
        );
        let playing = PlayerStatus {
            track_id: Some("a".into()),
            transition_seq: 4,
            ..polled(PlayerState::Playing, 179_000)
        };
        app.on_status(app.play_seq, Ok(playing));
        (app, spy)
    }

    const FORMAT_REFUSED: &str = "output: the device cannot play the source format";

    /// The engine moved on to `id`, whose format the output then refused.
    fn refused(id: &str, transition_seq: u64) -> PlayerStatus {
        PlayerStatus {
            duration: Duration::from_secs(210),
            track_id: Some(id.into()),
            transition_seq,
            ..failed(Failure::Other(FORMAT_REFUSED.into()), 0)
        }
    }

    fn upcoming_ids(app: &Lyra) -> Vec<String> {
        app.queue.upcoming(3).into_iter().map(|t| t.id).collect()
    }

    #[test]
    fn a_queued_song_the_output_refuses_shows_its_own_error_and_play_retries_it() {
        let (mut app, spy) = ending_song(true);
        let seq = app.play_seq;
        assert!(app.on_status(seq, Ok(refused("b", 5))));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(upcoming_ids(&app), ["c"]);
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(app.status.track_id.as_deref(), Some("b"));
        assert_eq!(app.status.duration, Duration::from_secs(210));
        assert_eq!(app.progress.position_ms(app.clock), 0.0);
        assert_eq!(app.toast.take().unwrap().text, FORMAT_REFUSED);
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a"], "nothing reopens");

        // An answer from before the failure changes nothing.
        let late = PlayerStatus {
            track_id: Some("a".into()),
            transition_seq: 4,
            ..polled(PlayerState::Playing, 179_500)
        };
        assert!(!app.on_status(seq, Ok(late)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.status.state, PlayerState::Error);

        app.toggle_play();
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "b"]);
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(app.status.position, Duration::ZERO);
        assert!(app.playback_pref().bit_perfect);

        // Refused again: it waits for the next Play, and does not skip to `c`.
        app.on_status(app.play_seq, Ok(refused("b", 5)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(app.toast.take().unwrap().text, FORMAT_REFUSED);
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "b"]);
    }

    #[test]
    fn an_output_error_only_moves_the_queue_to_a_song_the_engine_was_given() {
        for (id, transition_seq) in [("a", 4), ("unrelated", 4)] {
            let (mut app, spy) = ending_song(true);
            app.on_status(app.play_seq, Ok(refused(id, transition_seq)));
            assert_eq!(app.now.as_ref().unwrap().id, "a", "{id}");
            assert_eq!(upcoming_ids(&app), ["b", "c"], "{id}");
            assert_eq!(app.status.state, PlayerState::Error, "{id}");
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a"], "{id}");
        }
    }

    #[test]
    fn an_output_error_after_a_late_queue_edit_keeps_the_queue_in_step() {
        // Play Next came too late: the engine already had `b`.
        let (mut app, spy) = ending_song(true);
        app.play_next(vec![song("x", 170_000)]);
        app.on_status(app.play_seq, Ok(refused("b", 5)));
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(upcoming_ids(&app), ["x", "c"]);
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a"]);

        // Without `b`, the song that should follow waits for Play. With the device gone it would
        // open on another one. When none follows, the finished song can start over.
        type Edit = fn(&mut Lyra);
        let edits: [(Edit, &str, u64); 2] = [
            (|app| app.edit_queue(0, "b", QueueEdit::Remove), "c", 195),
            (Lyra::clear_queue, "a", 180),
        ];
        for (edit, held, secs) in edits {
            let (mut app, spy) = ending_song(true);
            edit(&mut app);
            let lost = PlayerStatus {
                position: Duration::from_millis(900),
                ..refused("b", 5)
            };
            app.on_status(app.play_seq, Ok(lost));
            assert_eq!(app.now.as_ref().unwrap().id, held);
            assert_eq!(app.queue.current().unwrap().id, held);
            assert_eq!(app.status.state, PlayerState::Error);
            assert_eq!(app.status.track_id.as_deref(), Some(held));
            assert_eq!(app.progress.position_ms(app.clock), 0.0);
            assert_eq!(app.progress.duration_ms(), secs as f64 * 1000.0);
            assert_eq!(app.toast.take().unwrap().text, FORMAT_REFUSED);
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a"], "{held} by itself");
            app.toggle_play();
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a", held]);
            assert_eq!(app.status.state, PlayerState::Playing);
        }
    }

    #[test]
    fn changing_output_and_seeking_after_refusal_wait_for_play() {
        for (remove, displayed) in [(false, "b"), (true, "c")] {
            let (mut app, spy) = ending_song(true);
            if remove {
                app.edit_queue(0, "b", QueueEdit::Remove);
            }
            app.on_status(app.play_seq, Ok(refused("b", 5)));
            assert_eq!(app.now.as_ref().unwrap().id, displayed);
            assert_eq!(app.status.state, PlayerState::Error);

            app.select_output_device("another-dac".into());
            app.seek_ms(12_000.0);
            assert_eq!(app.output_device.as_deref(), Some("another-dac"));
            assert_eq!(app.status.state, PlayerState::Error);
            assert_eq!(app.status.position, Duration::from_secs(12));
            assert!(spy.seek_calls.lock().unwrap().is_empty());
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a"]);

            app.toggle_play();
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a", displayed]);
            assert_eq!(app.status.state, PlayerState::Playing);
            assert_eq!(app.status.position, Duration::from_secs(12));
        }
    }

    #[test]
    fn a_song_refused_after_a_seek_near_the_end_is_not_taken_for_a_late_answer() {
        let (mut app, spy) = ending_song(true);
        let still_on_a = |app: &Lyra| {
            assert_eq!(app.now.as_ref().unwrap().id, "a");
            assert_eq!(app.status.state, PlayerState::Playing);
            assert!(app.progress.position_ms(app.clock) > 178_000.0);
        };
        app.defer_spawns = true;
        app.seek_ms(178_500.0);
        *spy.status.lock().unwrap() = Some(refused("b", 5));
        // Read before the player got to the seek, whichever of the two answers first.
        app.poll_status(app.clock);
        app.deferred_spawns.remove(1)(&mut app);
        still_on_a(&app);
        app.poll_status(app.clock);
        app.deferred_spawns.remove(0)(&mut app);
        app.deferred_spawns.remove(0)(&mut app);
        still_on_a(&app);

        // Read after it: the few seconds left are over, and `b` was refused.
        app.poll_status(app.clock);
        app.deferred_spawns.remove(0)(&mut app);
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(app.toast.take().unwrap().text, FORMAT_REFUSED);
        app.toggle_play();
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "b"]);
    }

    #[test]
    fn a_seek_that_finds_the_queued_song_refused_moves_on_to_it() {
        for (remove, displayed) in [(false, "b"), (true, "c")] {
            let (mut app, spy) = ending_song(true);
            if remove {
                app.edit_queue(0, "b", QueueEdit::Remove);
            }
            app.defer_spawns = true;
            // This poll still saw `a`, and answers last.
            app.poll_status(app.clock);
            *spy.status.lock().unwrap() = Some(refused("b", 5));
            app.seek_ms(60_000.0);
            app.deferred_spawns.remove(1)(&mut app);
            assert_eq!(app.now.as_ref().unwrap().id, displayed);
            assert_eq!(app.queue.current().unwrap().id, displayed);
            assert_eq!(app.status.state, PlayerState::Error);
            assert_eq!(app.progress.position_ms(app.clock), 0.0);
            assert_eq!(app.toast.take().unwrap().text, FORMAT_REFUSED);
            app.deferred_spawns.remove(0)(&mut app);
            assert_eq!(app.now.as_ref().unwrap().id, displayed);
            assert_eq!(app.status.state, PlayerState::Error);
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a"], "nothing reopens");

            app.defer_spawns = false;
            app.toggle_play();
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a", displayed]);
        }
    }

    #[test]
    fn a_seek_in_a_song_the_output_refused_keeps_its_place_for_play() {
        let (mut app, spy) = ending_song(true);
        *spy.status.lock().unwrap() = Some(refused("a", 4));
        app.seek_ms(60_000.0);
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(app.toast.take().unwrap().text, FORMAT_REFUSED);
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a"]);
        app.toggle_play();
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "a"]);
        assert_eq!(app.status.position, Duration::from_secs(60));
    }

    #[test]
    fn an_output_lost_after_a_late_removal_waits_for_play() {
        // The user may have paused before the player told of the song it moved on to.
        for (bit_perfect, user_paused) in [(true, false), (false, false), (true, true)] {
            let (mut app, spy) = ending_song(bit_perfect);
            app.edit_queue(0, "b", QueueEdit::Remove);
            if user_paused {
                app.toggle_play();
            }
            app.toast = None;
            let paused = PlayerStatus {
                duration: Duration::from_secs(210),
                track_id: Some("b".into()),
                transition_seq: 5,
                disconnected_output: (!user_paused).then(|| "Headphones".into()),
                ..polled(PlayerState::Paused, 900)
            };
            app.on_status(app.play_seq, Ok(paused.clone()));
            // The player goes on reporting the song it still has.
            app.on_status(app.play_seq, Ok(paused));
            assert_eq!(app.now.as_ref().unwrap().id, "c");
            assert_eq!(app.queue.current().unwrap().id, "c");
            assert!(!app.is_playing());
            assert_eq!(app.progress.position_ms(app.clock), 0.0);
            assert_eq!(
                app.toast.take().map(|toast| toast.text.to_string()),
                (!user_paused).then(|| "Paused because Headphones disconnected".to_string())
            );
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a"], "nothing opens");
            app.seek_ms(12_000.0);
            assert!(spy.seek_calls.lock().unwrap().is_empty());
            app.toggle_play();
            assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "c"]);
            assert_eq!(app.status.position, Duration::from_secs(12));
            // Nothing is left that could stop the song that Play has just opened.
            assert_eq!(spy.stop_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn the_open_output_list_is_read_again_once_bit_perfect_is_switched() {
        let (mut app, spy) = ending_song(true);
        app.toggle_output_picker();
        assert_eq!(*spy.listed.lock().unwrap(), [1]);
        app.toggle_bit_perfect();
        // Only the song that opened again tells where it plays.
        assert_eq!(*spy.listed.lock().unwrap(), [1, 2]);
        app.close_output_picker();
        app.toggle_bit_perfect();
        assert_eq!(*spy.listed.lock().unwrap(), [1, 2]);
        // Opening the quality popover after closing the picker refreshes the active output,
        // and reopening playback while it stays open refreshes again.
        app.toggle_quality_popover();
        assert_eq!(*spy.listed.lock().unwrap(), [1, 2, 3]);
        app.toggle_bit_perfect();
        assert_eq!(*spy.listed.lock().unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn the_open_output_list_follows_bit_perfect_sound_to_another_device() {
        let (mut app, spy) = ending_song(true);
        app.toggle_quality_popover();
        let on = |device: Option<&str>| PlayerStatus {
            output: device.map(Into::into),
            ..polled(PlayerState::Playing, 90_000)
        };
        let listed = || spy.listed.lock().unwrap().len();
        app.on_status(app.play_seq, Ok(on(Some("dac"))));
        let before = listed();
        app.on_status(app.play_seq, Ok(on(Some("dac"))));
        assert_eq!(listed(), before);
        // The DAC was unplugged during a pause, and Play went on elsewhere.
        app.toggle_play();
        app.toggle_play();
        app.on_status(app.play_seq, Ok(on(None)));
        app.on_status(app.play_seq, Ok(on(Some("speakers"))));
        assert_eq!(listed(), before + 2);
        app.close_quality_popover();
        app.on_status(app.play_seq, Ok(on(Some("dac"))));
        assert_eq!(listed(), before + 2);
    }

    #[test]
    fn a_failure_calls_off_a_song_that_is_still_opening() {
        let (mut app, spy) = ending_song(true);
        let stops = || spy.stop_calls.load(std::sync::atomic::Ordering::SeqCst);
        app.defer_spawns = true;
        app.next();
        app.fail_playback(None);
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(spy.superseded.lock().unwrap().last(), Some(&app.play_seq));
        assert_eq!(stops(), 1);
    }

    #[test]
    fn the_player_hears_of_pause_and_play_in_the_order_they_were_pressed() {
        let (mut app, spy) = ending_song(true);
        spy.wanted_paused.lock().unwrap().clear();
        app.toggle_play();
        app.toggle_play();
        app.toggle_play();
        assert_eq!(*spy.wanted_paused.lock().unwrap(), [true, false, true]);
        app.next();
        assert_eq!(spy.wanted_paused.lock().unwrap().last(), Some(&false));

        // While a song opens, the last press counts, and not a poll that is older than it.
        for pause in [false, true] {
            app.defer_spawns = true;
            app.open_current_at(0);
            app.toggle_play();
            if !pause {
                app.toggle_play();
                app.on_status(app.play_seq, Ok(polled(PlayerState::Paused, 0)));
            }
            app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
            assert_eq!(app.is_playing(), !pause);
            assert_eq!(spy.wanted_paused.lock().unwrap().last(), Some(&pause));
        }

        // One that tells of a lost output is not.
        app.open_current_at(0);
        let lost = PlayerStatus {
            disconnected_output: Some("DAC".into()),
            ..polled(PlayerState::Paused, 0)
        };
        app.on_status(app.play_seq, Ok(lost));
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        assert_eq!(app.status.state, PlayerState::Paused);
    }

    #[test]
    fn a_poll_from_before_the_song_opened_does_not_end_it() {
        let (mut app, spy) = ending_song(true);
        app.defer_spawns = true;
        app.open_current_at(0);
        *spy.status.lock().unwrap() = Some(PlayerStatus::default());
        app.poll_status(app.clock);
        let answer = app.deferred_spawns.pop().unwrap();
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        answer(&mut app);
        assert!(app.is_playing());

        // What it said about a lost output is asked for again, also during a pause.
        app.open_current_at(0);
        app.toggle_play();
        *spy.status.lock().unwrap() = Some(PlayerStatus {
            disconnected_output: Some("DAC".into()),
            ..polled(PlayerState::Paused, 0)
        });
        app.poll_status(app.clock);
        let answer = app.deferred_spawns.pop().unwrap();
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        app.toast = None;
        app.sync = false;
        answer(&mut app);
        assert!(app.toast.is_none());
        let again = app.deferred_spawns.pop().unwrap();
        again(&mut app);
        assert_eq!(
            app.toast.take().unwrap().text,
            "Paused because DAC disconnected"
        );
    }

    #[test]
    fn a_press_after_play_pauses_although_the_player_was_slow_to_go_on() {
        let (mut app, spy) = ending_song(true);
        app.toggle_play();
        app.defer_spawns = true;
        app.toggle_play();
        let paused = || polled(PlayerState::Paused, 179_000);
        app.on_status(app.play_seq, Ok(paused()));
        assert!(app.is_playing());
        app.toggle_play();
        assert!(!app.is_playing());
        assert_eq!(
            *spy.wanted_paused.lock().unwrap(),
            [false, true, false, true]
        );

        // Once Play is answered, a pause that is not the user's shows.
        app.defer_spawns = false;
        app.toggle_play();
        app.on_status(app.play_seq, Ok(paused()));
        assert!(!app.is_playing());
    }

    #[test]
    fn a_lost_output_shows_although_play_and_pause_came_before_it() {
        // Pause comes before the player has answered Play, or after that.
        for pause_first in [true, false] {
            let (mut app, spy) = ending_song(true);
            app.toggle_play();
            app.defer_spawns = true;
            app.toggle_play();
            let lost = PlayerStatus {
                disconnected_output: Some("DAC".into()),
                ..polled(PlayerState::Paused, 179_000)
            };
            *spy.status.lock().unwrap() = Some(lost.clone());
            app.on_status(app.play_seq, Ok(lost));
            if pause_first {
                app.toggle_play();
            }
            app.sync = false;
            let resumed = app.deferred_spawns.remove(0);
            resumed(&mut app);
            let mut poll = app.deferred_spawns.pop().unwrap();
            if !pause_first {
                app.toggle_play();
                poll(&mut app);
                poll = app.deferred_spawns.pop().unwrap();
            }
            assert!(app.toast.is_none());
            poll(&mut app);
            assert_eq!(
                app.toast.take().unwrap().text,
                "Paused because DAC disconnected"
            );
            assert!(!app.is_playing());
        }
    }

    #[test]
    fn rapid_bit_perfect_toggle_carries_order_so_a_late_enable_loses() {
        use lyra_core::{Playback, mock::MockPlayback};

        let (mut app, spy) = ending_song(false);
        app.toggle_bit_perfect(); // on
        app.toggle_bit_perfect(); // off

        let plays = spy.play_requests.lock().unwrap().clone();
        assert_eq!(plays.len(), 3);
        let PlayRequest(enable_seq, enable_track, enable_pref, enable_ms, enable_chosen) =
            &plays[1];
        let PlayRequest(disable_seq, disable_track, disable_pref, disable_ms, disable_chosen) =
            &plays[2];
        assert!(enable_pref.bit_perfect && !disable_pref.bit_perfect);
        assert!(disable_seq > enable_seq);
        assert_eq!(
            *spy.superseded.lock().unwrap(),
            [plays[0].0, *enable_seq, *disable_seq]
        );

        // Execute the two opposite requests in reverse order: disable first, stale enable second.
        let mock = MockPlayback::default();
        mock.play_for(
            *disable_seq,
            disable_track,
            *disable_pref,
            *disable_ms,
            *disable_chosen,
        )
        .unwrap();
        mock.play_for(
            *enable_seq,
            enable_track,
            *enable_pref,
            *enable_ms,
            *enable_chosen,
        )
        .unwrap();
        assert!(!mock.bit_perfect());

        // Also when the UI has already announced disable_seq before the stale enable runs.
        let mock = MockPlayback::default();
        mock.supersede_before(*disable_seq);
        mock.play_for(
            *enable_seq,
            enable_track,
            *enable_pref,
            *enable_ms,
            *enable_chosen,
        )
        .unwrap();
        assert!(!mock.bit_perfect());
        mock.play_for(
            *disable_seq,
            disable_track,
            *disable_pref,
            *disable_ms,
            *disable_chosen,
        )
        .unwrap();
        assert!(!mock.bit_perfect());
    }

    #[test]
    fn only_songs_the_user_starts_begin_a_new_bit_perfect_session() {
        let (mut app, spy) = ending_song(false);
        let chosen = |spy: &TransitionSpyPlayback| {
            let count = spy.chosen.load(std::sync::atomic::Ordering::SeqCst);
            (spy.play_calls.lock().unwrap().len(), count)
        };
        assert_eq!(chosen(&spy), (1, 1));
        // Repeat One starts the song over by itself.
        app.cycle_repeat();
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::One);
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(chosen(&spy), (2, 1));
        // So does a song whose stream died.
        app.on_status(app.play_seq, Ok(refused("a", 4)));
        assert_eq!(chosen(&spy), (3, 1));
        app.next();
        assert_eq!(chosen(&spy), (4, 2));
        app.status.state = PlayerState::Error;
        app.toggle_play();
        assert_eq!(chosen(&spy), (5, 3));
    }

    #[test]
    fn a_seek_back_from_the_end_is_not_a_press_of_play() {
        let (mut app, spy) = ending_song(true);
        let resumed = || spy.resumed.load(std::sync::atomic::Ordering::SeqCst);
        app.clear_queue();
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.status.state, PlayerState::Ended);
        app.seek_ms(60_000.0);
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(*spy.seek_calls.lock().unwrap(), [60_000]);
        assert_eq!(resumed(), 0);
        app.toggle_play();
        app.toggle_play();
        assert_eq!(resumed(), 1);
    }

    #[test]
    fn a_seek_after_a_failure_starts_the_song_again_without_bit_perfect() {
        let (mut app, spy) = ending_song(false);
        app.fail_playback(None);
        app.seek_ms(60_000.0);
        assert_eq!(*spy.seek_calls.lock().unwrap(), [60_000]);
    }

    #[test]
    fn a_seek_answered_while_the_song_opens_keeps_its_place() {
        let mut app = player();
        app.defer_spawns = true;
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.seek_ms(8_000.0);
        let answer = app.deferred_spawns.pop().unwrap();
        answer(&mut app);
        app.on_status(app.play_seq, Ok(polled(PlayerState::Loading, 0)));
        assert_eq!(app.progress.position_ms(app.clock), 8_000.0);
    }

    #[test]
    fn a_queued_song_refused_during_a_pause_stays_silent_until_play() {
        let (mut app, spy) = ending_song(true);
        app.toggle_play();
        app.toast = None;
        app.on_status(app.play_seq, Ok(refused("b", 5)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert!(app.toast.is_none());
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a"]);
        app.toggle_play();
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "b"]);

        let (mut app, spy) = ending_song(true);
        app.toggle_play();
        app.edit_queue(0, "b", QueueEdit::Remove);
        app.on_status(app.play_seq, Ok(refused("b", 5)));
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        assert!(app.toast.is_none());
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a"]);
        app.toggle_play();
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "c"]);
    }

    #[test]
    fn a_queued_song_that_fails_without_bit_perfect_does_not_stop_the_music() {
        let (mut app, spy) = ending_song(false);
        app.on_status(app.play_seq, Ok(refused("b", 5)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "b"]);

        let (mut app, spy) = ending_song(false);
        app.edit_queue(0, "b", QueueEdit::Remove);
        app.on_status(app.play_seq, Ok(refused("b", 5)));
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(*spy.play_calls.lock().unwrap(), ["a", "c"]);
    }

    #[test]
    fn a_play_button_says_why_nothing_plays() {
        for offline in [false, true] {
            let mut app = player();
            app.offline_mode = offline;
            app.play_album(
                if offline { "album-0" } else { "no-such-album" },
                Start::Play,
            );
            assert!(app.toast.is_some() && app.pending_play.is_none());
        }
    }

    #[test]
    fn a_music_video_opens_in_the_browser_and_leaves_the_music_playing() {
        let mut app = player();
        app.play_album("album-0", Start::Play);
        let playing = app.queue.current().unwrap().id.clone();
        let video = Track {
            id: "77".into(),
            title: "A video".into(),
            album_id: Some("album-should-not-be-used".into()),
            album: "Ignored Album".into(),
            is_music_video: true,
            ..Default::default()
        };
        app.open_item(&lyra_core::Item::Track(video), String::new());
        assert_eq!(app.queue.current().unwrap().id, playing);
        let link = app.open_link.as_deref().expect("music video link");
        assert_eq!(link, "https://music.apple.com/us/music-video/a-video/77");
        assert_eq!(
            crate::share::validate_music_video_url(link),
            Ok(link),
            "open_video must only queue a validated Apple Music video URL"
        );
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.text.as_str()),
            Some(tr!("toast.video_opening"))
        );
    }

    #[test]
    fn a_library_only_music_video_does_not_queue_a_browser_link() {
        let mut app = player();
        let video = Track {
            id: "i.77".into(),
            title: "Private video".into(),
            is_music_video: true,
            ..Default::default()
        };
        app.open_video(&video);
        assert_eq!(app.open_link, None);
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.text.as_str()),
            Some(tr!("toast.video_unsupported"))
        );
    }

    #[test]
    fn generic_playback_and_external_input_never_open_a_video_browser_link() {
        let mut app = player();
        app.play_album("album-0", Start::Play);
        let playing = app.queue.current().unwrap().id.clone();
        let video = Track {
            id: "77".into(),
            title: "A video".into(),
            is_music_video: true,
            ..Default::default()
        };
        app.play_tracks(vec![video.clone()], Start::Track(0));
        assert_eq!(app.open_link, None);
        assert_eq!(app.queue.current().unwrap().id, playing);
        assert_eq!(
            app.now.as_ref().map(|track| track.id.as_str()),
            Some(playing.as_str())
        );

        let song = Track {
            id: "audio".into(),
            title: "Audio".into(),
            duration_ms: 180_000,
            ..Default::default()
        };
        app.play_tracks(vec![video, song], Start::Play);
        assert_eq!(
            app.open_link, None,
            "autoplay must skip videos without a browser"
        );
        assert_eq!(app.queue.current().unwrap().id, "audio");

        let page = app.page.clone();
        let mut tx = rune::Tx::default();
        app.receive_external_url(
            "https://music.apple.com/us/music-video/shake-it-off/9",
            &mut tx,
        );
        assert_eq!(app.open_link, None);
        assert_eq!(app.page, page);
    }

    #[test]
    fn hostile_video_ids_and_queued_links_never_reach_the_browser_path() {
        let mut app = player();
        for bad in [
            "i.77",
            "../77",
            "77?i=1",
            "77&x",
            "https://evil.test/77",
            "",
            "  ",
        ] {
            let video = Track {
                id: bad.into(),
                title: "Hostile".into(),
                is_music_video: true,
                ..Default::default()
            };
            app.open_video(&video);
            assert_eq!(app.open_link, None, "{bad}");
            assert_eq!(
                app.toast.as_ref().map(|toast| toast.text.as_str()),
                Some(tr!("toast.video_unsupported")),
                "{bad}"
            );
        }
        for hostile in [
            "https://example.test/us/music-video/x/77",
            "http://music.apple.com/us/music-video/x/77",
            "https://music.apple.com/us/music-video/x/i.77",
            "https://music.apple.com/us/album/x/77",
            "https://music.apple.com/us/music-video/x/77?i=1",
            "javascript:alert(1)",
        ] {
            app.open_link = Some(hostile.into());
            assert!(app.drain_open_link().is_none(), "{hostile}");
            assert_eq!(app.open_link, None, "{hostile}");
        }
        let good = "https://music.apple.com/us/music-video/x/77";
        app.open_link = Some(good.into());
        assert_eq!(app.drain_open_link().as_deref(), Some(good));
        assert_eq!(app.open_link, None);

        app.open_video(&Track {
            id: "77".into(),
            title: "Audio only".into(),
            ..Default::default()
        });
        assert_eq!(app.open_link, None, "audio tracks are not video cards");
    }

    #[test]
    fn play_on_a_playlist_follows_what_the_page_shows() {
        let mut app = player();
        let tracks = ["c", "a", "b"].map(|id| Track {
            id: id.into(),
            title: id.into(),
            ..Default::default()
        });
        let playlist = lyra_core::Playlist {
            id: "p.x".into(),
            title: "X".into(),
            is_library: true,
            tracks: tracks.to_vec(),
            ..Default::default()
        };
        app.playlists.insert("p.x".into(), Load::Ready(playlist));
        app.go(Page::Playlist("p.x".into()));
        app.playlist_filter = rune::TextEdit::new("a");
        let view = crate::ui::view;
        let mut rt = rune::Runtime::new(app, view, (1280.0, 800.0), rune::Env::default());
        rt.frame(0.0);
        rt.frame(0.3);
        rt.click("hero-play");
        rt.frame(0.1);
        assert_eq!(rt.state.queue.track_ids(), ["a"]);
        assert_eq!(rt.state.current_row_key().as_deref(), Some("a-0"));
    }
}
