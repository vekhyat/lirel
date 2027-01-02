//! Account favourites and rating actions for songs and artists.
//!
//! All network writes carry the account epoch, are ignored after an account switch, and expose
//! optimistic state with rollback only for the latest in-flight operation. Hydration never
//! turns a failed or malformed response into an explicit “not favourite”.

use std::collections::HashSet;

use lyra_core::{Artist, FavoriteState, Item, Track};

use super::{Load, Lyra, catalog::FAVORITE_SYNC_SECS};

fn song_rating_id(track: &Track) -> Option<&str> {
    if track.is_music_video {
        return None;
    }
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

fn ambiguous_write_failure(err: &lyra_core::Error) -> bool {
    matches!(
        err,
        lyra_core::Error::Network(_) | lyra_core::Error::Engine(_)
    )
}

fn library_artist_catalog_id(artist: &Artist) -> Option<String> {
    let id = artist.catalog_id.as_deref()?.trim();
    (!id.is_empty() && !id.starts_with("r.") && !id.starts_with("l.") && !id.starts_with("p."))
        .then(|| id.to_string())
}

impl Lyra {
    fn rating_account_available(&self) -> bool {
        self.be.mock || self.settings.creds.signed_in()
    }

    /// Whether the song has an Apple rating resource ID and the account can rate it.
    pub fn can_favorite(&self, track: &Track) -> bool {
        self.rating_account_available() && song_rating_id(track).is_some()
    }

    /// Whether a favourite control may present a known account state.
    pub fn favorite_action_available(&self, track: &Track) -> bool {
        self.can_favorite(track) && self.favorite_state(track).is_known()
    }

    /// Clears every cached favourite on the UI thread as soon as an account ends,
    /// including the favourite marks on already-loaded artists.
    pub(super) fn reset_favorite_state_for_account(&mut self) {
        self.favorites.clear();
        self.favorited_here.clear();
        self.favorited_unsure.clear();
        self.favorites_from.clear();
        self.favorites_stale.clear();
        self.favorite_states.clear();
        self.favorite_pending.clear();
        self.favorite_seq = self.favorite_seq.wrapping_add(1);
        self.favorite_hydrate_seq = self.favorite_hydrate_seq.wrapping_add(1);
        self.favorite_hydrate_ids.clear();
        self.favorite_hydrate_epoch = self.favorite_hydrate_epoch.wrapping_add(1);
        self.favorites_catalog_complete = false;
        self.unfavorited_here.clear();
        self.suggest_less_pending.clear();
        self.artist_favorite_pending.clear();
        self.artist_favorite_overrides.clear();
        self.artist_favorite_seq = self.artist_favorite_seq.wrapping_add(1);
        for load in self.artists.values_mut() {
            if let Load::Ready(artist) = load {
                artist.favorite = FavoriteState::Unknown;
            }
        }
        for load in self.lib_artist_detail.values_mut() {
            if let Load::Ready(artist) = load {
                artist.favorite = FavoriteState::Unknown;
            }
        }
        if let Load::Ready(list) = &mut self.lib_artists {
            for artist in list {
                artist.favorite = FavoriteState::Unknown;
            }
        }
        if let Load::Ready(results) = &mut self.results {
            for item in &mut results.top {
                if let Item::Artist(artist) = item {
                    artist.favorite = FavoriteState::Unknown;
                }
            }
            for artist in &mut results.artists {
                artist.favorite = FavoriteState::Unknown;
            }
        }
        for item in &mut self.suggestions.top {
            if let Item::Artist(artist) = item {
                artist.favorite = FavoriteState::Unknown;
            }
        }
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
        !track.is_music_video
            && song_keys(track)
                .iter()
                .any(|key| self.favorite_pending.contains_key(key))
    }

    pub fn is_suggest_less_pending(&self, track: &Track) -> bool {
        !track.is_music_video
            && song_keys(track)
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
    /// Responses are matched per song ID, so a newer disjoint request does not discard an
    /// earlier reply, while pending mutations and recent local overrides are never overwritten
    /// by an older or lagging server answer.
    pub fn hydrate_song_favorites<'a>(&mut self, tracks: impl IntoIterator<Item = &'a Track>) {
        if self.offline_mode
            || !self.can_spawn()
            || !self.rating_account_available()
            || !self.be.catalog.supports_song_favorites()
        {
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
            if self.favorite_hydrate_ids.contains_key(id) {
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
        let epoch = self.favorite_hydrate_epoch;
        for id in &ids {
            self.favorite_hydrate_ids.insert(id.clone(), seq);
        }
        self.spawn(
            "song favorites",
            move |be| be.catalog.song_favorites(&ids),
            move |s, result| s.finish_song_favorite_hydration(epoch, seq, result),
        );
    }

    /// Hydrates the playing song so every surface (play bar, menus, now playing) can show
    /// its account state without waiting for a page load.
    pub(super) fn hydrate_now_playing_favorites(&mut self) {
        if let Some(track) = self.now.clone() {
            self.hydrate_song_favorites(std::iter::once(&track));
        }
    }

    fn finish_song_favorite_hydration(
        &mut self,
        epoch: u64,
        seq: u64,
        result: lyra_core::Result<Vec<(String, FavoriteState)>>,
    ) -> bool {
        if epoch != self.favorite_hydrate_epoch {
            return false;
        }
        let entries = match result {
            Ok(entries) => entries,
            Err(err) => {
                self.favorite_hydrate_ids.retain(|_, token| *token != seq);
                log::debug!("song favorites hydration unavailable: {err}");
                return false;
            }
        };
        let mut changed = false;
        for (raw_id, state) in entries {
            let id = raw_id.trim();
            if id.is_empty() || self.favorite_hydrate_ids.get(id).copied() != Some(seq) {
                continue;
            }
            self.favorite_hydrate_ids.remove(id);
            if !state.is_known() {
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
        // Clear any remaining IDs belonging to this finished batch (e.g. omitted by a partial
        // server answer) so they are not permanently skipped by future hydration requests.
        self.favorite_hydrate_ids.retain(|_, token| *token != seq);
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
        if !self.rating_account_available() {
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
            move |s, err| {
                s.finish_song_favorite_failure(&track_undo, &keys_undo, seq, before, err);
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
        err: &lyra_core::Error,
    ) {
        if !self.pending_favorite_matches(keys, seq) {
            return;
        }
        for key in keys {
            self.favorite_pending.remove(key);
        }
        let ambiguous = ambiguous_write_failure(err);
        let state = if ambiguous {
            self.favorites_catalog_complete = false;
            FavoriteState::Unknown
        } else {
            before
        };
        self.apply_song_favorite_cache(track, state);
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
        if !self.rating_account_available() {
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
            move |s, ()| s.finish_suggest_less(&track_done, &keys_done, before, true, false),
            move |s, err| {
                s.finish_suggest_less(
                    &track_undo,
                    &keys_undo,
                    before,
                    false,
                    ambiguous_write_failure(err),
                )
            },
        );
    }

    fn finish_suggest_less(
        &mut self,
        track: &Track,
        keys: &[String],
        before: FavoriteState,
        success: bool,
        ambiguous: bool,
    ) {
        for key in keys {
            self.suggest_less_pending.remove(key);
        }
        if !success {
            if ambiguous {
                self.favorites_catalog_complete = false;
                self.apply_song_favorite_cache(track, FavoriteState::Unknown);
                self.record_song_state_override(keys, FavoriteState::Unknown);
            }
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

    /// Hydrates the open library artist detail from a verified catalog relationship ID, never
    /// from an inferred or library-scoped ID.
    pub(super) fn hydrate_library_artist_detail_favorite(&mut self, page_id: &str) {
        if self.offline_mode || !self.can_spawn() || !self.rating_account_available() {
            return;
        }
        let Some((catalog_id, list_state)) = (|| {
            let Load::Ready(artist) = self.lib_artist_detail.get(page_id)? else {
                return None;
            };
            if artist.favorite.is_known() {
                return None;
            }
            let catalog_id = library_artist_catalog_id(artist)?;
            let list_state = self.lib_artists.ready().and_then(|list| {
                list.iter()
                    .find(|candidate| {
                        candidate.id == page_id
                            || candidate.catalog_id.as_deref().map(str::trim)
                                == Some(catalog_id.as_str())
                    })
                    .map(|candidate| candidate.favorite)
                    .filter(|state| state.is_known())
            });
            Some((catalog_id, list_state))
        })() else {
            return;
        };
        if let Some(state) = list_state {
            self.apply_artist_favorite_state(&catalog_id, Some(page_id), state);
            return;
        }
        // The detail catalog request already hydrates this mark with bounded GET retries.
        // Retrying the same catalog artist here would duplicate those attempts.
        if self.be.catalog.hydrates_library_artist_favorites() {
            return;
        }
        self.spawn_library_artist_favorite_hydration(page_id.to_string(), catalog_id);
    }

    fn spawn_library_artist_favorite_hydration(&mut self, page_id: String, catalog_id: String) {
        let epoch = self.settings.epoch();
        let worker_epoch = epoch.clone();
        let generation = self.catalog_gen;
        self.spawn(
            "library artist favorites",
            move |be| {
                if !worker_epoch.current() {
                    return None;
                }
                match worker_epoch.request(|| be.catalog.artist_summary(&catalog_id)) {
                    Ok(Some(artist)) if artist.favorite.is_known() => {
                        Some((page_id, catalog_id, artist.favorite))
                    }
                    Ok(_) => None,
                    Err(lyra_core::Error::Unauthorized) => None,
                    Err(err) => {
                        log::debug!("library artist favorite unavailable for {catalog_id}: {err}");
                        None
                    }
                }
            },
            move |s, entry| {
                if generation != s.catalog_gen || !epoch.current() {
                    return false;
                }
                let Some((page_id, catalog_id, state)) = entry else {
                    return false;
                };
                if !state.is_known() || s.artist_favorite_pending.contains_key(&catalog_id) {
                    return false;
                }
                if let Some((_, at)) = s.artist_favorite_overrides.get(&catalog_id).copied()
                    && s.clock - at < FAVORITE_SYNC_SECS
                {
                    return false;
                }
                s.apply_artist_favorite_state(&catalog_id, Some(&page_id), state);
                true
            },
        );
    }

    fn favorite_artist(&self, page_id: &str) -> Option<&Artist> {
        if let Some(artist) = self.artists.get(page_id).and_then(Load::ready) {
            return Some(artist);
        }
        if let Some(artist) = self.lib_artist_detail.get(page_id).and_then(Load::ready) {
            return Some(artist);
        }
        if let Some(artist) = self
            .lib_artists
            .ready()
            .and_then(|list| list.iter().find(|artist| artist.id == page_id))
        {
            return Some(artist);
        }
        match self.resolve_library_artist_catalog_id(page_id) {
            super::ArtistCatalogResolution::Resolved(id) => {
                self.artists.get(&id).and_then(Load::ready)
            }
            _ => None,
        }
    }

    /// The page artist's favourite state (`Unknown` until Apple returned it).
    pub fn artist_favorite_state(&self, page_id: &str) -> FavoriteState {
        self.favorite_artist(page_id)
            .map_or(FavoriteState::Unknown, |artist| artist.favorite)
    }

    /// Whether the page has a usable catalog artist ID and a known favourite state.
    pub fn artist_favorite_available(&self, page_id: &str) -> bool {
        self.rating_account_available()
            && self.favorite_artist(page_id).is_some_and(|artist| {
                artist.favorite.is_known() && self.catalog_artist_id(artist).is_some()
            })
    }

    pub fn is_artist_favorite_pending(&self, page_id: &str) -> bool {
        self.favorite_artist(page_id)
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
        let Some(artist) = self.favorite_artist(page_id).cloned() else {
            return;
        };
        let before = artist.favorite;
        if !before.is_known() || !self.rating_account_available() {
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
                    None,
                );
            },
            move |s, err| {
                s.finish_artist_favorite(
                    &target_undo,
                    Some(&page_undo),
                    &name_undo,
                    seq,
                    before,
                    Some(err),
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
        error: Option<&lyra_core::Error>,
    ) {
        if self.artist_favorite_pending.get(catalog_id).copied() != Some(seq) {
            return;
        }
        self.artist_favorite_pending.remove(catalog_id);
        if error.is_none() {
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
            let state = if error.is_some_and(ambiguous_write_failure) {
                FavoriteState::Unknown
            } else {
                state
            };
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
    fn stale_hydration_cannot_overwrite_recent_pending_or_newer_id_state() {
        let mut app = app();
        let epoch = app.favorite_hydrate_epoch;
        let song = track("401");
        app.favorite_states
            .insert("401".into(), FavoriteState::NotFavorite);
        app.unfavorited_here.insert("401".into(), app.clock);
        app.favorite_hydrate_ids.insert("401".into(), 7);
        assert!(!app.finish_song_favorite_hydration(
            epoch,
            7,
            Ok(vec![("401".into(), FavoriteState::Favorite)])
        ));
        assert_eq!(app.favorite_state(&song), FavoriteState::NotFavorite);

        let pending = track("402");
        app.favorite_pending
            .insert("402".into(), (1, FavoriteState::Favorite));
        app.favorite_hydrate_ids.insert("402".into(), 7);
        assert!(!app.finish_song_favorite_hydration(
            epoch,
            7,
            Ok(vec![("402".into(), FavoriteState::NotFavorite)])
        ));
        assert_eq!(app.favorite_state(&pending), FavoriteState::Favorite);

        // A newer disjoint request does not make an earlier reply stale.
        let third = track("403");
        app.favorite_hydrate_ids.insert("403".into(), 7);
        app.favorite_hydrate_seq = 8;
        assert!(app.finish_song_favorite_hydration(
            epoch,
            7,
            Ok(vec![("403".into(), FavoriteState::Favorite)])
        ));
        assert_eq!(app.favorite_state(&third), FavoriteState::Favorite);

        // A newer request for the same ID does win.
        app.favorite_hydrate_ids.insert("403".into(), 8);
        assert!(!app.finish_song_favorite_hydration(
            epoch,
            7,
            Ok(vec![("403".into(), FavoriteState::NotFavorite)])
        ));
        assert_eq!(app.favorite_state(&third), FavoriteState::Favorite);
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
        assert_eq!(
            app.artist_favorite_state(id),
            FavoriteState::Unknown,
            "sign-out clears loaded artist favourite marks immediately"
        );
        let signout = std::mem::take(&mut app.deferred_spawns);
        for callback in signout {
            callback(&mut app);
        }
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

    #[test]
    fn ambiguous_favorite_failure_clears_cached_state_for_rehydration() {
        let mut app = app();
        let song = track("901");
        app.hydrate_song_favorites(std::iter::once(&song));
        assert_eq!(app.favorite_state(&song), FavoriteState::NotFavorite);

        // The server accepts the write, but its response never reaches the client.
        app.be.catalog.set_song_favorite("901", true).unwrap();
        let keys = song_keys(&song);
        app.favorites_catalog_complete = true;
        app.favorite_pending
            .insert("901".into(), (1, FavoriteState::Favorite));
        app.finish_song_favorite_failure(
            &song,
            &keys,
            1,
            FavoriteState::NotFavorite,
            &lyra_core::Error::Network("response timed out".into()),
        );
        assert!(!app.favorites_catalog_complete);
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
        assert!(!app.favorite_states.contains_key("901"));

        app.hydrate_song_favorites(std::iter::once(&song));
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);
    }

    #[test]
    fn library_artist_detail_uses_the_resolved_catalog_artist_for_favorites() {
        let mut app = app();
        let page_id = "r.detail";
        app.lib_artist_detail.insert(
            page_id.into(),
            Load::Ready(artist(
                page_id,
                Some("artist-2"),
                FavoriteState::NotFavorite,
            )),
        );
        assert!(app.artist_favorite_available(page_id));
        app.toggle_artist_favorite(page_id);
        assert_eq!(app.artist_favorite_state(page_id), FavoriteState::Favorite);
        assert_eq!(
            app.be.catalog.artist("artist-2").unwrap().favorite,
            FavoriteState::Favorite
        );
    }

    #[test]
    fn music_videos_never_hydrate_or_send_song_ratings() {
        let mut app = app();
        app.be.catalog.set_song_favorite("9002", true).unwrap();
        app.be.catalog.set_song_favorite("i.clip", true).unwrap();
        app.be.catalog.set_song_favorite("9001", true).unwrap();
        let video = Track {
            id: "9002".into(),
            cloud_id: Some("i.clip".into()),
            title: "Clip".into(),
            is_music_video: true,
            ..Track::default()
        };
        let song = track("9001");

        app.defer_spawns = true;
        app.hydrate_song_favorites(std::iter::once(&video));
        assert!(
            app.deferred_spawns.is_empty(),
            "music videos must not request song ratings hydration"
        );
        assert!(!app.can_favorite(&video));
        assert!(!app.favorite_action_available(&video));
        assert_eq!(app.favorite_state(&video), FavoriteState::Unknown);
        app.toggle_favorite(&video);
        app.suggest_less(&video);
        assert!(app.favorite_pending.is_empty());
        assert!(app.suggest_less_pending.is_empty());
        assert!(!app.is_favorite_pending(&video));
        assert!(!app.is_song_rating_pending(&video));
        assert!(!app.favorites.contains("9002") && !app.favorites.contains("i.clip"));
        assert_eq!(app.favorite_state(&video), FavoriteState::Unknown);

        // A mixed album/list hydration requests and applies only the audio song.
        app.defer_spawns = false;
        app.hydrate_song_favorites([&video, &song]);
        assert_eq!(app.favorite_state(&song), FavoriteState::Favorite);
        assert_eq!(app.favorite_state(&video), FavoriteState::Unknown);
    }

    #[test]
    fn unknown_library_artist_favorites_hydrate_via_catalog_flow_and_preserve_offline_failure() {
        let mut detail_app = app();
        detail_app.lib_artists = Load::Ready(vec![artist(
            "r.lib",
            Some("artist-2"),
            FavoriteState::Unknown,
        )]);
        detail_app.lib_artist_detail.insert(
            "r.lib".into(),
            Load::Ready(artist("r.lib", Some("artist-2"), FavoriteState::Unknown)),
        );
        assert!(!detail_app.artist_favorite_available("r.lib"));
        detail_app.hydrate_library_artist_detail_favorite("r.lib");
        assert_eq!(
            detail_app.artist_favorite_state("r.lib"),
            FavoriteState::NotFavorite
        );
        assert!(detail_app.artist_favorite_available("r.lib"));

        let mut offline = app();
        offline.lib_artists = Load::Ready(vec![artist(
            "r.off",
            Some("artist-2"),
            FavoriteState::Unknown,
        )]);
        offline.lib_artist_detail.insert(
            "r.off".into(),
            Load::Ready(artist("r.off", Some("artist-2"), FavoriteState::Unknown)),
        );
        offline.offline_mode = true;
        offline.hydrate_library_artist_detail_favorite("r.off");
        assert_eq!(
            offline.artist_favorite_state("r.off"),
            FavoriteState::Unknown
        );
        assert!(!offline.artist_favorite_available("r.off"));

        let mut failing = app();
        failing.lib_artists = Load::Ready(vec![artist(
            "r.bad",
            Some("bad-catalog"),
            FavoriteState::Unknown,
        )]);
        failing.lib_artist_detail.insert(
            "r.bad".into(),
            Load::Ready(artist("r.bad", Some("bad-catalog"), FavoriteState::Unknown)),
        );
        let toast_before = failing.toast.clone();
        failing.hydrate_library_artist_detail_favorite("r.bad");
        assert_eq!(
            failing.artist_favorite_state("r.bad"),
            FavoriteState::Unknown,
            "failed catalog hydration must not fabricate a favorite state"
        );
        assert_eq!(failing.toast, toast_before);

        let mut stale = app();
        stale.lib_artists = Load::Ready(vec![artist(
            "r.stale",
            Some("artist-2"),
            FavoriteState::Unknown,
        )]);
        stale.lib_artist_detail.insert(
            "r.stale".into(),
            Load::Ready(artist("r.stale", Some("artist-2"), FavoriteState::Unknown)),
        );
        stale.defer_spawns = true;
        stale.hydrate_library_artist_detail_favorite("r.stale");
        assert_eq!(stale.deferred_spawns.len(), 1);
        let hydration = stale.deferred_spawns.remove(0);
        stale.sign_out();
        assert_eq!(
            stale.lib_artists.ready().unwrap()[0].favorite,
            FavoriteState::Unknown
        );
        hydration(&mut stale);
        assert_eq!(
            stale.lib_artists.ready().unwrap()[0].favorite,
            FavoriteState::Unknown,
            "stale account hydration cannot apply after sign-out"
        );
    }

    #[test]
    fn signed_out_real_account_cannot_toggle_or_suggest_less() {
        let mut app = app();
        let song = track("902");
        app.hydrate_song_favorites(std::iter::once(&song));
        app.be.mock = false;
        app.settings.creds = lyra_core::Credentials::default();
        app.defer_spawns = true;

        assert!(!app.can_favorite(&song));
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
        app.toggle_favorite(&song);
        app.suggest_less(&song);
        assert!(app.deferred_spawns.is_empty());
        assert!(app.favorite_pending.is_empty());
        assert!(app.suggest_less_pending.is_empty());
        assert_eq!(app.favorite_state(&song), FavoriteState::Unknown);
    }

    #[test]
    fn duplicate_in_flight_song_favorite_hydration_is_deduplicated_and_omitted_ids_recover() {
        let mut app = app();
        let first = track("950");
        let second = track("951");
        app.be.catalog.set_song_favorite("950", true).unwrap();
        app.sync = false;
        app.defer_spawns = true;

        app.hydrate_song_favorites([&first, &second]);
        assert_eq!(app.deferred_spawns.len(), 1);
        // Overlapping hydration for already-in-flight IDs must not spawn duplicate requests.
        app.hydrate_song_favorites([&first, &second]);
        assert_eq!(app.deferred_spawns.len(), 1);

        // If a partial reply omits an ID, that ID is cleared from `favorite_hydrate_ids`
        // so a subsequent hydration attempt can retry it.
        let seq = app.favorite_hydrate_seq;
        let epoch = app.favorite_hydrate_epoch;
        let _ = app.deferred_spawns.remove(0);
        assert!(app.finish_song_favorite_hydration(
            epoch,
            seq,
            Ok(vec![("950".into(), FavoriteState::Favorite)])
        ));
        assert_eq!(app.favorite_state(&first), FavoriteState::Favorite);
        assert!(!app.favorite_hydrate_ids.contains_key("951"));

        app.hydrate_song_favorites(std::iter::once(&second));
        assert_eq!(app.deferred_spawns.len(), 1);
        app.deferred_spawns.remove(0)(&mut app);
        assert_eq!(app.favorite_state(&second), FavoriteState::NotFavorite);
    }
}
