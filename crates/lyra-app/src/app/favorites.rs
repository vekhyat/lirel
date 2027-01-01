//! Account favourites and rating actions for songs and artists.
//!
//! All network writes carry the account epoch, are ignored after an account switch, and expose
//! optimistic state with rollback only for the latest in-flight operation. Hydration never
//! turns a failed or malformed response into an explicit “not favourite”.

use std::collections::HashSet;

use lyra_core::{Artist, FavoriteState, Item, Track};

use super::{Load, Lyra, catalog::FAVORITE_SYNC_SECS};

fn song_rating_id(track: &Track) -> Option<&str> {
    let id = track.id.trim();
    let candidate = if !id.is_empty() {
        id
    } else {
        track.cloud_id.as_deref().map(str::trim).unwrap_or("")
    };
    if candidate.is_empty()
        || matches!(
            candidate.split_once('.').map(|(prefix, _)| prefix),
            Some("r" | "l" | "p")
        )
    {
        return None;
    }
    Some(candidate)
}

fn song_keys(track: &Track) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    let id = track.id.trim();
    if !id.is_empty() {
        keys.push(id.to_string());
    }
    if let Some(cloud) = track.cloud_id.as_deref().map(str::trim)
        && !cloud.is_empty()
        && !keys.iter().any(|key| key == cloud)
    {
        keys.push(cloud.to_string());
    }
    keys
}

fn artist_matches(artist: &Artist, catalog_id: &str, page_id: Option<&str>) -> bool {
    artist.id == catalog_id
        || artist.catalog_id.as_deref() == Some(catalog_id)
        || page_id.is_some_and(|page| artist.id == page)
}

impl Lyra {
    /// Whether the song has an Apple rating resource ID (catalog or `i.*` library song).
    pub fn can_favorite(&self, track: &Track) -> bool {
        song_rating_id(track).is_some()
    }

    /// Known account favourite state, or `Unknown` before hydration succeeds.
    pub fn favorite_state(&self, track: &Track) -> FavoriteState {
        if !self.can_favorite(track) {
            return FavoriteState::Unknown;
        }
        let keys = song_keys(track);
        for key in &keys {
            if let Some((_, state)) = self.favorite_pending.get(key) {
                return *state;
            }
        }
        for key in &keys {
            if self.favorites.contains(key) {
                return FavoriteState::Favorite;
            }
        }
        for key in &keys {
            if let Some(state) = self.favorite_states.get(key)
                && state.is_known()
            {
                return *state;
            }
        }
        if self.favorites_catalog_complete {
            return FavoriteState::NotFavorite;
        }
        FavoriteState::Unknown
    }

    pub fn is_favorite(&self, track: &Track) -> bool {
        self.favorite_state(track) == FavoriteState::Favorite
    }

    pub fn is_favorite_pending(&self, track: &Track) -> bool {
        song_keys(track)
            .iter()
            .any(|key| self.favorite_pending.contains_key(key))
    }

    pub fn is_suggest_less_pending(&self, track: &Track) -> bool {
        song_keys(track)
            .iter()
            .any(|key| self.suggest_less_pending.contains(key))
    }

    /// Whether either song rating action is still in flight for this track.
    pub fn is_song_rating_pending(&self, track: &Track) -> bool {
        self.is_favorite_pending(track) || self.is_suggest_less_pending(track)
    }

    fn recently_favorite_changed(&self, key: &str) -> bool {
        let recent = self.clock - FAVORITE_SYNC_SECS;
        self.favorited_here.get(key).is_some_and(|at| *at > recent)
            || self
                .unfavorited_here
                .get(key)
                .is_some_and(|at| *at > recent)
    }

    fn apply_song_favorite_cache(&mut self, track: &Track, state: FavoriteState) {
        let keys = song_keys(track);
        for key in keys {
            match state {
                FavoriteState::Favorite => {
                    self.favorites.insert(key.clone());
                    self.favorite_states.insert(key, FavoriteState::Favorite);
                }
                FavoriteState::NotFavorite => {
                    self.favorites.remove(&key);
                    self.favorite_states.insert(key, FavoriteState::NotFavorite);
                }
                FavoriteState::Unknown => {
                    self.favorites.remove(&key);
                    self.favorite_states.remove(&key);
                }
            }
        }
    }

    fn record_song_state_override(&mut self, keys: &[String], state: FavoriteState) {
        match state {
            FavoriteState::Favorite => {
                for key in keys {
                    self.favorited_here.insert(key.clone(), self.clock);
                    self.favorited_unsure.remove(key);
                    self.unfavorited_here.remove(key);
                }
            }
            FavoriteState::NotFavorite => {
                for key in keys {
                    self.favorited_here.remove(key);
                    self.favorited_unsure.remove(key);
                    self.unfavorited_here.insert(key.clone(), self.clock);
                }
            }
            FavoriteState::Unknown => {
                for key in keys {
                    self.favorited_here.remove(key);
                    self.favorited_unsure.remove(key);
                    self.unfavorited_here.remove(key);
                }
            }
        }
    }

    /// Hydrates actual account state for visible songs that are not known yet.
    ///
    /// Only the newest hydration request may apply; pending mutations and recent local
    /// overrides are never overwritten by an older or lagging server answer.
    pub fn hydrate_song_favorites<'a>(&mut self, tracks: impl IntoIterator<Item = &'a Track>) {
        if self.offline_mode || !self.can_spawn() || !self.be.catalog.supports_song_favorites() {
            return;
        }
        if !self.be.mock && !self.settings.creds.signed_in() {
            return;
        }
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for track in tracks {
            let Some(id) = song_rating_id(track) else {
                continue;
            };
            let keys = song_keys(track);
            if keys.iter().any(|key| {
                self.favorite_pending.contains_key(key)
                    || self.suggest_less_pending.contains(key)
                    || self.recently_favorite_changed(key)
                    || self.favorites.contains(key)
                    || self.favorite_states.contains_key(key)
            }) {
                continue;
            }
            if self.favorites_catalog_complete {
                continue;
            }
            if seen.insert(id.to_string()) {
                ids.push(id.to_string());
            }
        }
        if ids.is_empty() {
            return;
        }
        self.favorite_hydrate_seq = self.favorite_hydrate_seq.wrapping_add(1);
        let seq = self.favorite_hydrate_seq;
        let epoch = self.catalog_gen;
        self.spawn(
            "song favorites",
            move |be| be.catalog.song_favorites(&ids),
            move |s, result| s.finish_song_favorite_hydration(epoch, seq, result),
        );
    }

    fn finish_song_favorite_hydration(
        &mut self,
        epoch: u64,
        seq: u64,
        result: lyra_core::Result<Vec<(String, FavoriteState)>>,
    ) -> bool {
        if epoch != self.catalog_gen || seq != self.favorite_hydrate_seq {
            return false;
        }
        let entries = match result {
            Ok(entries) => entries,
            Err(err) => {
                log::debug!("song favorites hydration unavailable: {err}");
                return false;
            }
        };
        let mut changed = false;
        for (raw_id, state) in entries {
            let id = raw_id.trim();
            if id.is_empty() || !state.is_known() {
                continue;
            }
            if self.favorite_pending.contains_key(id)
                || self.suggest_less_pending.contains(id)
                || self.recently_favorite_changed(id)
            {
                continue;
            }
            match state {
                FavoriteState::Favorite => {
                    let inserted = self.favorites.insert(id.to_string());
                    let state_changed =
                        self.favorite_states.insert(id.to_string(), state) != Some(state);
                    changed |= inserted || state_changed;
                }
                FavoriteState::NotFavorite => {
                    // A fully loaded Favorite Songs playlist or an alias key may already say
                    // favourite; keep that stronger signal until the playlist reloads.
                    if self.favorites.contains(id) {
                        continue;
                    }
                    let state_changed =
                        self.favorite_states.insert(id.to_string(), state) != Some(state);
                    changed |= state_changed;
                }
                FavoriteState::Unknown => {}
            }
        }
        changed
    }

    /// Toggles the song favourite: adds a positive rating or removes it.
    pub fn toggle_favorite(&mut self, track: &Track) {
        let Some(id) = song_rating_id(track).map(str::to_string) else {
            return;
        };
        let keys = song_keys(track);
        if keys.iter().any(|key| {
            self.favorite_pending.contains_key(key) || self.suggest_less_pending.contains(key)
        }) {
            return;
        }
        if self.offline_mode {
            self.show_info_toast(tr!("toast.favourite_offline"));
            return;
        }
        let before = self.favorite_state(track);
        let desired = if before == FavoriteState::Favorite {
            FavoriteState::NotFavorite
        } else {
            FavoriteState::Favorite
        };
        self.favorite_seq = self.favorite_seq.wrapping_add(1);
        let seq = self.favorite_seq;
        for key in &keys {
            self.favorite_pending.insert(key.clone(), (seq, desired));
        }
        self.apply_song_favorite_cache(track, desired);
        self.record_song_state_override(&keys, desired);
        self.recommender
            .note_favorite(track, desired == FavoriteState::Favorite);
        self.persist_recommender();

        let track_done = track.clone();
        let keys_done = keys.clone();
        let track_undo = track.clone();
        let keys_undo = keys.clone();
        let target = id.clone();
        self.spawn_account_change(
            "favorite",
            tr!("toast.favourite_update_failed"),
            move |be, epoch| {
                epoch.request(|| {
                    be.catalog
                        .set_song_favorite(&target, desired == FavoriteState::Favorite)
                })
            },
            move |s, ()| {
                s.finish_song_favorite_success(&track_done, &keys_done, seq, desired);
            },
            move |s, _| {
                s.finish_song_favorite_failure(&track_undo, &keys_undo, seq, before);
            },
        );
    }

    fn pending_favorite_matches(&self, keys: &[String], seq: u64) -> bool {
        keys.iter().any(|key| {
            self.favorite_pending
                .get(key)
                .is_some_and(|(pending, _)| *pending == seq)
        })
    }

    fn finish_song_favorite_success(
        &mut self,
        track: &Track,
        keys: &[String],
        seq: u64,
        desired: FavoriteState,
    ) {
        if !self.pending_favorite_matches(keys, seq) {
            return;
        }
        for key in keys {
            self.favorite_pending.remove(key);
        }
        self.apply_song_favorite_cache(track, desired);
        self.record_song_state_override(keys, desired);
        let title = track.title.clone();
        if desired == FavoriteState::Favorite {
            self.show_toast(tr!("toast.favourite_added", title = title));
        } else {
            self.show_toast(tr!("toast.favourite_removed", title = title));
        }
    }

    fn finish_song_favorite_failure(
        &mut self,
        track: &Track,
        keys: &[String],
        seq: u64,
        before: FavoriteState,
    ) {
        if !self.pending_favorite_matches(keys, seq) {
            return;
        }
        for key in keys {
            self.favorite_pending.remove(key);
        }
        self.apply_song_favorite_cache(track, before);
        self.record_song_state_override(keys, FavoriteState::Unknown);
        self.recommender
            .note_favorite(track, before == FavoriteState::Favorite);
        self.persist_recommender();
    }

    /// Stores Apple's “Suggest Less like this” dislike for a song.
    pub fn suggest_less(&mut self, track: &Track) {
        let Some(id) = song_rating_id(track).map(str::to_string) else {
            return;
        };
        let keys = song_keys(track);
        if keys.iter().any(|key| {
            self.favorite_pending.contains_key(key) || self.suggest_less_pending.contains(key)
        }) {
            return;
        }
        if self.offline_mode {
            self.show_info_toast(tr!("toast.favourite_offline"));
            return;
        }
        let before = self.favorite_state(track);
        for key in &keys {
            self.suggest_less_pending.insert(key.clone());
        }
        let track_done = track.clone();
        let keys_done = keys.clone();
        let track_undo = track.clone();
        let keys_undo = keys.clone();
        self.spawn_account_change(
            "suggest less",
            tr!("toast.suggest_less_failed"),
            move |be, epoch| epoch.request(|| be.catalog.suggest_less(&id)),
            move |s, ()| s.finish_suggest_less(&track_done, &keys_done, before, true),
            move |s, _| s.finish_suggest_less(&track_undo, &keys_undo, before, false),
        );
    }

    fn finish_suggest_less(
        &mut self,
        track: &Track,
        keys: &[String],
        before: FavoriteState,
        success: bool,
    ) {
        for key in keys {
            self.suggest_less_pending.remove(key);
        }
        if !success {
            return;
        }
        // A dislike replaces a positive rating on Apple's side, so the local favourite cache
        // follows it and a lagging Favorite Songs playlist cannot immediately restore the heart.
        self.apply_song_favorite_cache(track, FavoriteState::NotFavorite);
        self.record_song_state_override(keys, FavoriteState::NotFavorite);
        if before == FavoriteState::Favorite {
            self.recommender.note_favorite(track, false);
            self.persist_recommender();
        }
        self.show_toast(tr!("toast.suggest_less_done", title = track.title.clone()));
    }

    // ── Artist favourites ───────────────────────────────────────────────────

    /// The page artist's favourite state (`Unknown` until Apple returned it).
    pub fn artist_favorite_state(&self, page_id: &str) -> FavoriteState {
        self.artists
            .get(page_id)
            .and_then(Load::ready)
            .map_or(FavoriteState::Unknown, |artist| artist.favorite)
    }

    /// Whether the page has a usable catalog artist ID and a known favourite state.
    pub fn artist_favorite_available(&self, page_id: &str) -> bool {
        self.artists
            .get(page_id)
            .and_then(Load::ready)
            .is_some_and(|artist| {
                artist.favorite.is_known() && self.catalog_artist_id(artist).is_some()
            })
    }

    pub fn is_artist_favorite_pending(&self, page_id: &str) -> bool {
        self.artists
            .get(page_id)
            .and_then(Load::ready)
            .and_then(|artist| self.catalog_artist_id(artist))
            .is_some_and(|id| self.artist_favorite_pending.contains_key(&id))
    }

    /// Applies a stale-load guard: a recent local toggle wins over an older artist response.
    pub(super) fn reconcile_artist_favorite(&mut self, artist: &mut Artist) {
        let Some(id) = self.catalog_artist_id(artist) else {
            return;
        };
        if let Some((state, at)) = self.artist_favorite_overrides.get(&id).copied() {
            if self.clock - at < FAVORITE_SYNC_SECS {
                artist.favorite = state;
            } else {
                self.artist_favorite_overrides.remove(&id);
            }
        }
    }

    fn apply_artist_favorite_state(
        &mut self,
        catalog_id: &str,
        page_id: Option<&str>,
        state: FavoriteState,
    ) {
        for load in self.artists.values_mut() {
            if let Load::Ready(artist) = load
                && artist_matches(artist, catalog_id, page_id)
            {
                artist.favorite = state;
            }
        }
        for load in self.lib_artist_detail.values_mut() {
            if let Load::Ready(artist) = load
                && artist_matches(artist, catalog_id, page_id)
            {
                artist.favorite = state;
            }
        }
        if let Load::Ready(list) = &mut self.lib_artists {
            for artist in list {
                if artist_matches(artist, catalog_id, page_id) {
                    artist.favorite = state;
                }
            }
        }
        if let Load::Ready(results) = &mut self.results {
            for item in &mut results.top {
                if let Item::Artist(artist) = item
                    && artist_matches(artist, catalog_id, page_id)
                {
                    artist.favorite = state;
                }
            }
            for artist in &mut results.artists {
                if artist_matches(artist, catalog_id, page_id) {
                    artist.favorite = state;
                }
            }
        }
        for item in &mut self.suggestions.top {
            if let Item::Artist(artist) = item
                && artist_matches(artist, catalog_id, page_id)
            {
                artist.favorite = state;
            }
        }
    }

    /// Toggles the page artist's favourite using its resolved catalog ID, never an `r.*` ID.
    pub fn toggle_artist_favorite(&mut self, page_id: &str) {
        let Some(artist) = self.artists.get(page_id).and_then(Load::ready).cloned() else {
            return;
        };
        let before = artist.favorite;
        if !before.is_known() {
            return;
        }
        if self.offline_mode {
            self.show_info_toast(tr!("toast.favourite_offline"));
            return;
        }
        let Some(catalog_id) = self.catalog_artist_id(&artist) else {
            self.show_error_toast(tr!("toast.artist_favourite_unavailable"));
            return;
        };
        if self.artist_favorite_pending.contains_key(&catalog_id) {
            return;
        }
        let desired = FavoriteState::from_bool(!before.is_favorite());
        self.artist_favorite_seq = self.artist_favorite_seq.wrapping_add(1);
        let seq = self.artist_favorite_seq;
        self.artist_favorite_pending.insert(catalog_id.clone(), seq);
        self.artist_favorite_overrides
            .insert(catalog_id.clone(), (desired, self.clock));
        self.apply_artist_favorite_state(&catalog_id, Some(page_id), desired);

        let target = catalog_id.clone();
        let target_done = catalog_id.clone();
        let target_undo = catalog_id.clone();
        let page_done = page_id.to_string();
        let page_undo = page_id.to_string();
        let name_done = artist.name.clone();
        let name_undo = artist.name.clone();
        self.spawn_account_change(
            "favorite artist",
            tr!("toast.artist_favourite_failed"),
            move |be, epoch| {
                epoch.request(|| {
                    be.catalog
                        .set_artist_favorite(&target, desired == FavoriteState::Favorite)
                })
            },
            move |s, ()| {
                s.finish_artist_favorite(
                    &target_done,
                    Some(&page_done),
                    &name_done,
                    seq,
                    desired,
                    true,
                );
            },
            move |s, _| {
                s.finish_artist_favorite(
                    &target_undo,
                    Some(&page_undo),
                    &name_undo,
                    seq,
                    before,
                    false,
                );
            },
        );
    }

    fn finish_artist_favorite(
        &mut self,
        catalog_id: &str,
        page_id: Option<&str>,
        name: &str,
        seq: u64,
        state: FavoriteState,
        success: bool,
    ) {
        if self.artist_favorite_pending.get(catalog_id).copied() != Some(seq) {
            return;
        }
        self.artist_favorite_pending.remove(catalog_id);
        if success {
            self.artist_favorite_overrides
                .insert(catalog_id.to_string(), (state, self.clock));
            self.apply_artist_favorite_state(catalog_id, page_id, state);
            if state == FavoriteState::Favorite {
                self.show_toast(tr!("toast.artist_favourite_added", artist = name));
            } else {
                self.show_toast(tr!("toast.artist_favourite_removed", artist = name));
            }
        } else {
            self.artist_favorite_overrides.remove(catalog_id);
            self.apply_artist_favorite_state(catalog_id, page_id, state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Load, Page, Saved, ToastKind};
    use crate::backend::Backend;

    fn app() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            ..Track::default()
        }
    }

    fn artist(id: &str, catalog_id: Option<&str>, favorite: FavoriteState) -> Artist {
        Artist {
            id: id.into(),
            catalog_id: catalog_id.map(str::to_string),
            name: format!("Artist {id}"),
            favorite,
            ..Artist::default()
        }
    }

    #[test]
    fn hydration_distinguishes_unknown_favorite_and_not_favorite() {
        let mut app = app();
        let favorite = Track {
            cloud_id: Some("i.lib101".into()),
            ..track("101")
        };
        let other = track("102");
        app.be.catalog.set_song_favorite("101", true).unwrap();
        assert_eq!(app.favorite_state(&favorite), FavoriteState::Unknown);
        assert_eq!(app.favorite_state(&other), FavoriteState::Unknown);

        app.hydrate_song_favorites([&favorite, &other]);
        assert_eq!(app.favorite_state(&favorite), FavoriteState::Favorite);
        assert_eq!(app.favorite_state(&other), FavoriteState::NotFavorite);
        assert!(app.is_favorite(&favorite));
        assert!(!app.is_favorite(&other));
    }

    #[test]
    fn favorite_and_unfavorite_update_mock_state_and_library_ids() {
        let mut app = app();
        let catalog = track("201");
        app.hydrate_song_favorites(std::iter::once(&catalog));
        assert_eq!(app.favorite_state(&catalog), FavoriteState::NotFavorite);

        app.toggle_favorite(&catalog);
        assert_eq!(app.favorite_state(&catalog), FavoriteState::Favorite);
        assert_eq!(
            app.be.catalog.song_favorites(&["201".into()]).unwrap(),
            [("201".to_string(), FavoriteState::Favorite)]
        );
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("Added")));

        app.toggle_favorite(&catalog);
        assert_eq!(app.favorite_state(&catalog), FavoriteState::NotFavorite);
        assert!(!app.favorites.contains("201"));
        assert_eq!(
            app.be.catalog.song_favorites(&["201".into()]).unwrap(),
            [("201".to_string(), FavoriteState::NotFavorite)]
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Removed"))
        );

        let library = track("i.Uploaded");
        assert!(app.can_favorite(&library));
        app.toggle_favorite(&library);
        assert_eq!(app.favorite_state(&library), FavoriteState::Favorite);
        assert_eq!(
            app.be
                .catalog
                .song_favorites(&["i.Uploaded".into()])
                .unwrap(),
            [("i.Uploaded".to_string(), FavoriteState::Favorite)]
        );
    }

    #[test]
    fn failed_song_favorite_rolls_back_and_reports_without_changing_false_state() {
        let mut app = app();
        let refused = track(lyra_core::mock::FAIL_FAVORITE_SONG);
        app.hydrate_song_favorites(std::iter::once(&refused));
        assert_eq!(app.favorite_state(&refused), FavoriteState::NotFavorite);

        app.toggle_favorite(&refused);
        assert_eq!(app.favorite_state(&refused), FavoriteState::NotFavorite);
        assert!(!app.is_favorite_pending(&refused));
        let toast = app.toast.as_ref().expect("failure feedback");
        assert_eq!(toast.kind, ToastKind::Error);
        assert!(toast.text.contains("Could not update"));
    }

    #[test]
    fn deferred_favorite_keeps_optimistic_state_and_blocks_double_submit() {
        let mut app = app();
        let song = track("301");
        app.hydrate_song_favorites(std::iter::once(&song));
        app.sync = false;
        app.defer_spawns = true;
        app.toggle_favorite(&song);
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);
        assert!(app.is_favorite_pending(&song));
        let queued = app.deferred_spawns.len();
        app.toggle_favorite(&song);
        assert_eq!(app.deferred_spawns.len(), queued, "second toggle ignored");
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);

        app.deferred_spawns.remove(0)(&mut app);
        assert!(!app.is_favorite_pending(&song));
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("Added")));
    }

    #[test]
    fn stale_favorite_callback_cannot_change_a_new_session() {
        let mut app = app();
        let song = track("302");
        app.hydrate_song_favorites(std::iter::once(&song));
        app.sync = false;
        app.defer_spawns = true;
        app.toggle_favorite(&song);
        let stale = app.deferred_spawns.remove(0);
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);

        app.sign_out();
        app.deferred_spawns.pop().unwrap()(&mut app);
        let toast_before = app.toast.clone();
        stale(&mut app);

        assert_eq!(app.toast, toast_before, "stale success must stay silent");
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
        assert!(app.favorites.is_empty());
        assert!(!app.is_favorite_pending(&song));
    }

    #[test]
    fn stale_hydration_cannot_overwrite_recent_or_pending_state() {
        let mut app = app();
        let song = track("401");
        app.favorite_states
            .insert("401".into(), FavoriteState::NotFavorite);
        app.unfavorited_here.insert("401".into(), app.clock);
        app.favorite_hydrate_seq = 7;
        assert!(!app.finish_song_favorite_hydration(
            app.catalog_gen,
            7,
            Ok(vec![("401".into(), FavoriteState::Favorite)])
        ));
        assert_eq!(app.favorite_state(&song), FavoriteState::NotFavorite);

        let pending = track("402");
        app.favorite_pending
            .insert("402".into(), (1, FavoriteState::Favorite));
        assert!(!app.finish_song_favorite_hydration(
            app.catalog_gen,
            7,
            Ok(vec![("402".into(), FavoriteState::NotFavorite)])
        ));
        assert_eq!(app.favorite_state(&pending), FavoriteState::Favorite);

        app.favorite_hydrate_seq = 8;
        assert!(!app.finish_song_favorite_hydration(
            app.catalog_gen,
            7,
            Ok(vec![("403".into(), FavoriteState::Favorite)])
        ));
        assert_eq!(app.favorite_state(&track("403")), FavoriteState::Unknown);
    }

    #[test]
    fn suggest_less_removes_favorite_cache_and_reports_failure_without_rollback_noise() {
        let mut app = app();
        let song = track("501");
        app.hydrate_song_favorites(std::iter::once(&song));
        app.toggle_favorite(&song);
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);
        app.suggest_less(&song);
        assert_eq!(app.favorite_state(&song), FavoriteState::NotFavorite);
        assert!(!app.favorites.contains("501"));
        assert_eq!(
            app.be.catalog.song_favorites(&["501".into()]).unwrap(),
            [("501".to_string(), FavoriteState::NotFavorite)]
        );
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("fewer")));

        let refused = track(lyra_core::mock::FAIL_SUGGEST_LESS);
        app.hydrate_song_favorites(std::iter::once(&refused));
        app.suggest_less(&refused);
        assert_eq!(app.favorite_state(&refused), FavoriteState::NotFavorite);
        assert!(!app.is_suggest_less_pending(&refused));
        assert_eq!(app.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error));
    }

    #[test]
    fn stale_suggest_less_callback_is_ignored_after_sign_out() {
        let mut app = app();
        let song = track("502");
        app.hydrate_song_favorites(std::iter::once(&song));
        app.toggle_favorite(&song);
        app.sync = false;
        app.defer_spawns = true;
        app.suggest_less(&song);
        let stale = app.deferred_spawns.remove(0);
        assert!(app.is_suggest_less_pending(&song));
        app.sign_out();
        app.deferred_spawns.pop().unwrap()(&mut app);
        let toast_before = app.toast.clone();
        stale(&mut app);
        assert_eq!(app.toast, toast_before);
        assert!(!app.is_suggest_less_pending(&song));
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
    }

    #[test]
    fn artist_favorite_hydrates_toggles_uses_catalog_id_and_rolls_back() {
        let mut app = app();
        app.be
            .catalog
            .set_artist_favorite("artist-4", true)
            .unwrap();
        app.go(Page::Artist("artist-4".into()));
        assert_eq!(
            app.artist_favorite_state("artist-4"),
            FavoriteState::Favorite
        );
        assert!(app.artist_favorite_available("artist-4"));

        app.toggle_artist_favorite("artist-4");
        assert_eq!(
            app.artist_favorite_state("artist-4"),
            FavoriteState::NotFavorite
        );
        assert_eq!(
            app.be.catalog.artist("artist-4").unwrap().favorite,
            FavoriteState::NotFavorite
        );
        app.toggle_artist_favorite("artist-4");
        assert_eq!(
            app.artist_favorite_state("artist-4"),
            FavoriteState::Favorite
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("favourites"))
        );

        let library_page = "r.lib";
        app.artists.insert(
            library_page.into(),
            Load::Ready(artist(
                library_page,
                Some("artist-2"),
                FavoriteState::NotFavorite,
            )),
        );
        app.toggle_artist_favorite(library_page);
        assert_eq!(
            app.artist_favorite_state(library_page),
            FavoriteState::Favorite
        );
        assert_eq!(
            app.be.catalog.artist("artist-2").unwrap().favorite,
            FavoriteState::Favorite,
            "the resolved catalog artist ID, not r.lib, must be sent"
        );

        let failed_id = lyra_core::mock::FAIL_ARTIST_FAVORITE;
        app.artists.insert(
            failed_id.into(),
            Load::Ready(artist(failed_id, None, FavoriteState::NotFavorite)),
        );
        app.toggle_artist_favorite(failed_id);
        assert_eq!(
            app.artist_favorite_state(failed_id),
            FavoriteState::NotFavorite
        );
        assert!(!app.is_artist_favorite_pending(failed_id));
        assert_eq!(app.toast.as_ref().map(|t| t.kind), Some(ToastKind::Error));
    }

    #[test]
    fn unknown_artist_favorite_is_not_sent_or_optimistically_changed() {
        let mut app = app();
        let id = "artist-5";
        app.artists.insert(
            id.into(),
            Load::Ready(artist(id, None, FavoriteState::Unknown)),
        );
        assert_eq!(app.artist_favorite_state(id), FavoriteState::Unknown);
        assert!(!app.artist_favorite_available(id));
        app.toggle_artist_favorite(id);
        assert_eq!(app.artist_favorite_state(id), FavoriteState::Unknown);
        assert!(!app.is_artist_favorite_pending(id));
    }

    #[test]
    fn stale_artist_callback_and_old_artist_load_preserve_recent_toggle() {
        let mut app = app();
        let id = "artist-3";
        app.artists.insert(
            id.into(),
            Load::Ready(artist(id, None, FavoriteState::NotFavorite)),
        );
        app.toggle_artist_favorite(id);
        assert_eq!(app.artist_favorite_state(id), FavoriteState::Favorite);

        let mut stale_page = artist(id, None, FavoriteState::NotFavorite);
        app.reconcile_artist_favorite(&mut stale_page);
        assert_eq!(stale_page.favorite, FavoriteState::Favorite);
        app.clock += FAVORITE_SYNC_SECS + 1.0;
        let mut expired_page = artist(id, None, FavoriteState::NotFavorite);
        app.reconcile_artist_favorite(&mut expired_page);
        assert_eq!(expired_page.favorite, FavoriteState::NotFavorite);

        app.artists.insert(
            id.into(),
            Load::Ready(artist(id, None, FavoriteState::NotFavorite)),
        );
        app.clock = 0.0;
        app.sync = false;
        app.defer_spawns = true;
        app.toggle_artist_favorite(id);
        let stale_callback = app.deferred_spawns.remove(0);
        app.sign_out();
        app.deferred_spawns.pop().unwrap()(&mut app);
        let toast_before = app.toast.clone();
        stale_callback(&mut app);
        assert_eq!(app.toast, toast_before);
        assert!(app.artists.is_empty());
        assert!(app.artist_favorite_pending.is_empty());
    }

    #[test]
    fn a_hydration_reply_from_the_old_account_is_dropped_after_session_expiry() {
        let mut app = app();
        let song = track("601");
        app.be.catalog.set_song_favorite("601", true).unwrap();
        app.sync = false;
        app.defer_spawns = true;
        app.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.hydrate_song_favorites(std::iter::once(&song));
        assert_eq!(app.deferred_spawns.len(), 1);
        assert!(app.expire_session());
        app.deferred_spawns.remove(0)(&mut app);
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
        assert!(!app.favorites.contains("601"));
    }

    #[test]
    fn a_hydration_reply_is_dropped_as_soon_as_sign_out_begins() {
        let mut app = app();
        let song = track("602");
        app.be.catalog.set_song_favorite("602", true).unwrap();
        app.sync = false;
        app.defer_spawns = true;
        app.hydrate_song_favorites(std::iter::once(&song));
        assert_eq!(app.deferred_spawns.len(), 1);
        app.sign_out();
        let hydration = app.deferred_spawns.remove(0);
        hydration(&mut app);
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
        assert!(!app.favorites.contains("602"));
    }

    #[test]
    fn a_newer_hydration_does_not_discard_an_earlier_disjoint_reply() {
        let mut app = app();
        let first = track("701");
        let second = track("702");
        app.be.catalog.set_song_favorite("701", true).unwrap();
        app.sync = false;
        app.defer_spawns = true;
        app.hydrate_song_favorites(std::iter::once(&first));
        app.hydrate_song_favorites(std::iter::once(&second));
        assert_eq!(app.deferred_spawns.len(), 2);
        let earlier = app.deferred_spawns.remove(0);
        let later = app.deferred_spawns.remove(0);
        earlier(&mut app);
        later(&mut app);
        assert_eq!(app.favorite_state(&first), FavoriteState::Favorite);
        assert_eq!(app.favorite_state(&second), FavoriteState::NotFavorite);
    }

    #[test]
    fn starting_a_track_hydrates_the_now_playing_favorite_state() {
        let mut app = app();
        let song = track("801");
        app.be.catalog.set_song_favorite("801", true).unwrap();
        app.play_tracks(vec![song], crate::queue::Start::Track(0));
        let now = app.now.as_ref().expect("a playing track");
        assert_eq!(app.favorite_state(now), FavoriteState::Favorite);
    }
}
