//! Audio quality, output device picker, equalizer, and Song "Get Info" sheet.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use lyra_core::{
    DEFAULT_VOCAL_LEVEL, EQ_BAND_Q, EQ_BANDS_HZ, EQ_PREAMP_MAX_DB, EQ_PREAMP_MIN_DB, EqProfile,
    EqualizerMode, EqualizerPreset, LoudnessSettings, ParamFilter, ParamFilterKind, QualityPref,
    SingAlongSettings, SpatialMode, Track, TransitionMode,
};

use super::{Load, Lyra};

/// State of the Song "Get Info" sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackInfoSheet {
    pub track: Track,
    pub loading: bool,
    pub album_tracks: Option<usize>,
    pub album_copyright: Option<String>,
}

/// Held while the output changes: one change at a time.
static SWITCHING: Mutex<()> = Mutex::new(());

fn eq_profile_error(err: crate::eq_profile::EqProfileError) -> String {
    match err {
        crate::eq_profile::EqProfileError::TooLarge => {
            tr!("sound.eq_profile_too_large").to_string()
        }
        crate::eq_profile::EqProfileError::Io => tr!("sound.eq_profile_read_failed").to_string(),
        crate::eq_profile::EqProfileError::NotProfile => {
            tr!("sound.eq_profile_not_profile").to_string()
        }
    }
}

fn is_legacy_alsa_virtual_id(id: &str) -> bool {
    let lc = id.trim().to_ascii_lowercase();
    matches!(lc.as_str(), "default" | "null" | "pipewire" | "pulse")
        || lc.starts_with("sysdefault:")
        || lc.starts_with("dmix:")
        || lc.starts_with("dsnoop:")
        || lc.starts_with("front:")
        || lc.starts_with("surround")
}

impl Lyra {
    // ── Settings ────────────────────────────────────────────────────────────

    pub fn set_quality(&mut self, q: QualityPref) {
        if self.pref == q {
            return;
        }
        self.pref = q;
        self.save_soon();
        self.prefetch();
        self.reopen_for_new_sound();
    }

    pub fn toggle_dolby_atmos(&mut self) {
        self.dolby_atmos = !self.dolby_atmos;
        self.apply_dolby_atmos();
    }

    pub fn toggle_atmos_spatial_only(&mut self) {
        self.atmos_spatial_only = !self.atmos_spatial_only;
        self.apply_dolby_atmos();
    }

    fn apply_dolby_atmos(&mut self) {
        self.save_soon();
        self.prefetch();
        self.reopen_for_new_sound();
    }

    /// Opens the song at the same spot in the quality chosen now. A paused one waits for Play.
    fn reopen_for_new_sound(&mut self) {
        if self.now.is_none() {
            return;
        }
        if self.is_playing() {
            let pos = self.progress.position_ms(self.clock) as u64;
            self.open_current_at(pos);
        } else {
            self.old_sound = Some(self.play_seq);
        }
    }

    pub fn set_spatial_audio(&mut self, mode: SpatialMode) {
        if self.spatial_audio == mode {
            return;
        }
        self.spatial_audio = mode;
        self.save_soon();
        self.prefetch();
        if self.dolby_atmos {
            self.reopen_for_new_sound();
        }
    }

    pub fn toggle_apple_binaural(&mut self) {
        self.apple_binaural = !self.apple_binaural;
        self.save_soon();
        self.prefetch();
        if self.dolby_atmos {
            self.reopen_for_new_sound();
        }
    }

    // ── Audio output, transitions, equalizer & Get Info ─────────────────────

    pub fn toggle_bit_perfect(&mut self) {
        self.bit_perfect = !self.bit_perfect;
        self.sync_mpris();
        self.save_soon();
        self.reopen_for_new_sound();
        self.prefetch();
    }

    /// Applies saved output device, transition mode & equalizer state on launch.
    pub(super) fn restore_audio_prefs(&mut self) {
        let dev = self
            .output_device
            .clone()
            .filter(|id| !is_legacy_alsa_virtual_id(id));
        if self.output_device.is_some() && dev.is_none() {
            self.output_device = None;
            self.save_soon();
        }
        let eq = self.equalizer.clone();
        let transition = self.transition_mode;
        let loudness_norm = self.loudness_norm;
        let sing_along = self.sing_along;
        self.choose_volume();
        let choice = Arc::clone(&self.output_choice);
        self.spawn(
            "restore audio",
            move |be| {
                let _ = be.apply_volume();
                let _ = be.playback.set_transition_mode(transition);
                let _ = be.playback.set_loudness_norm(loudness_norm);
                let _ = be.playback.set_sing_along(sing_along);
                if let Some(id) = dev.as_deref() {
                    let _one = SWITCHING.lock().unwrap_or_else(|e| e.into_inner());
                    // Not once the user has chosen another.
                    if choice.load(Ordering::Acquire) == 0 {
                        let _ = be.playback.set_output_device(id);
                    }
                }
                if eq.enabled {
                    let _ = be.playback.set_equalizer(&eq);
                }
            },
            |_, _| false,
        );
    }

    pub fn toggle_loudness_norm(&mut self) {
        self.loudness_norm.enabled = !self.loudness_norm.enabled;
        let settings = self.loudness_norm.normalized();
        self.loudness_norm = settings;
        self.save_soon();
        self.spawn(
            "set loudness norm",
            move |be| be.playback.set_loudness_norm(settings),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("loudness normalisation update failed: {e}");
                }
                false
            },
        );
    }

    pub fn set_loudness_target_lufs(&mut self, target_lufs: f32) {
        let clamped = LoudnessSettings::clamp_target_lufs(target_lufs);
        if (self.loudness_norm.target_lufs - clamped).abs() < 1e-4 {
            return;
        }
        self.loudness_norm.target_lufs = clamped;
        let settings = self.loudness_norm;
        self.save_soon();
        self.spawn(
            "set loudness target",
            move |be| be.playback.set_loudness_norm(settings),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("loudness target update failed: {e}");
                }
                false
            },
        );
    }

    pub fn toggle_sing_along(&mut self) {
        let mut settings = self.sing_along.normalized();
        settings.enabled = !settings.enabled;
        // Full vocals leave the song untouched, so switching on would do nothing audible.
        if settings.enabled && settings.vocal_level >= 1.0 {
            settings.vocal_level = DEFAULT_VOCAL_LEVEL;
        }
        self.sing_along = settings;
        self.save_soon();
        self.spawn(
            "set sing-along",
            move |be| be.playback.set_sing_along(settings),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("sing-along update failed: {e}");
                }
                false
            },
        );
    }

    pub fn set_sing_along_vocal_level_preview(&mut self, level: f32) {
        let snapped = (SingAlongSettings::clamp_vocal_level(level) * 100.0).round() / 100.0;
        if (self.sing_along.vocal_level - snapped).abs() < 1e-4 {
            return;
        }
        self.sing_along.vocal_level = snapped;
        let settings = self.sing_along;
        self.spawn(
            "preview sing-along level",
            move |be| be.playback.set_sing_along(settings),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("sing-along preview failed: {e}");
                }
                false
            },
        );
    }

    pub fn set_sing_along_vocal_level(&mut self, level: f32) {
        let snapped = (SingAlongSettings::clamp_vocal_level(level) * 100.0).round() / 100.0;
        self.sing_along.vocal_level = snapped;
        let settings = self.sing_along;
        self.save_soon();
        self.spawn(
            "set sing-along level",
            move |be| be.playback.set_sing_along(settings),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("sing-along level update failed: {e}");
                }
                false
            },
        );
    }

    pub fn set_transition_mode(&mut self, mode: TransitionMode) {
        let mode = mode.normalized();
        if let TransitionMode::Crossfade {
            secs,
            preserve_albums,
        } = mode
        {
            self.crossfade_secs = secs;
            self.crossfade_preserve_albums = preserve_albums;
        }
        if self.transition_mode == mode {
            return;
        }
        self.transition_mode = mode;
        self.save_soon();
        self.spawn(
            "set transition mode",
            move |be| be.playback.set_transition_mode(mode),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("transition mode update failed: {e}");
                }
                false
            },
        );
    }

    pub fn set_crossfade_secs_preview(&mut self, secs: f32) {
        let snapped = (TransitionMode::clamp_crossfade_secs(secs) * 2.0).round() / 2.0;
        self.crossfade_secs = snapped;
        self.transition_mode = TransitionMode::Crossfade {
            secs: snapped,
            preserve_albums: self.crossfade_preserve_albums,
        };
    }

    pub fn set_crossfade_secs(&mut self, secs: f32) {
        let secs = TransitionMode::clamp_crossfade_secs(secs);
        self.crossfade_secs = secs;
        let mode = TransitionMode::Crossfade {
            secs,
            preserve_albums: self.crossfade_preserve_albums,
        };
        self.transition_mode = mode;
        self.save_soon();
        self.spawn(
            "set transition mode",
            move |be| be.playback.set_transition_mode(mode),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("transition mode update failed: {e}");
                }
                false
            },
        );
    }

    pub fn toggle_crossfade_preserve_albums(&mut self) {
        self.crossfade_preserve_albums = !self.crossfade_preserve_albums;
        let mode = TransitionMode::Crossfade {
            secs: self.crossfade_secs,
            preserve_albums: self.crossfade_preserve_albums,
        };
        self.set_transition_mode(mode);
    }

    pub fn toggle_output_picker(&mut self) {
        self.output_picker_open = !self.output_picker_open;
        if self.output_picker_open {
            self.menu = None;
            self.playlist_menu = None;
            self.quality_popover_open = false;
            self.output_error = None;
            self.refresh_output_devices();
        }
    }

    pub fn close_output_picker(&mut self) {
        self.output_picker_open = false;
    }

    pub fn toggle_quality_popover(&mut self) {
        if self.quality.is_none() {
            self.quality_popover_open = false;
            return;
        }
        self.quality_popover_open = !self.quality_popover_open;
        if self.quality_popover_open {
            self.menu = None;
            self.playlist_menu = None;
            self.output_picker_open = false;
            self.refresh_output_devices();
        }
    }

    pub fn close_quality_popover(&mut self) {
        self.quality_popover_open = false;
    }

    pub fn open_audio_quality_settings(&mut self) {
        self.quality_popover_open = false;
        self.output_picker_open = false;
        self.fullscreen = false;
        self.go(super::Page::Settings);
    }

    /// Whether something on screen names the output in use.
    pub(super) fn shows_outputs(&self) -> bool {
        self.output_picker_open || self.quality_popover_open || self.page == super::Page::Settings
    }

    pub fn refresh_output_devices(&mut self) {
        if self.output_devices.is_idle() {
            self.output_devices = Load::Loading;
        }
        self.outputs_seq += 1;
        let seq = self.outputs_seq;
        self.spawn(
            "output devices",
            |be| be.playback.output_devices(),
            move |s, res| {
                // An older answer can be from before the song moved.
                if seq != s.outputs_seq {
                    return false;
                }
                s.output_devices = Load::from(res);
                true
            },
        );
    }

    /// Switches audio output live to `device_id` (`""` = system default).
    pub fn select_output_device(&mut self, device_id: String) {
        let saved_id = if device_id.is_empty() {
            None
        } else {
            Some(device_id.clone())
        };
        self.output_device = saved_id;
        self.output_error = None;
        self.end_mix();
        if let Load::Ready(devices) = &mut self.output_devices {
            for d in devices.iter_mut() {
                d.active = if device_id.is_empty() {
                    d.system_default
                } else {
                    d.id == device_id
                };
            }
        }
        self.save_soon();
        let play = self.play_seq;
        let latest = Arc::clone(&self.output_choice);
        let choice = latest.fetch_add(1, Ordering::AcqRel) + 1;
        self.switching_output = Some(play);
        // Lists asked for before this are from before the switch.
        self.outputs_seq += 1;
        let seq = self.outputs_seq;
        let lost = Arc::clone(&self.output_lost);
        self.spawn(
            "set output device",
            move |be| {
                // Only to the output chosen last.
                let _one = SWITCHING.lock().unwrap_or_else(|e| e.into_inner());
                if latest.load(Ordering::Acquire) != choice {
                    return None;
                }
                let res = be.playback.set_output_device(&device_id);
                if res.is_err() {
                    // Moving the song reopens it, so it stopped. The next switch only sees that
                    // nothing plays.
                    lost.store(play, Ordering::Release);
                }
                let list = be.playback.output_devices().ok();
                Some((res, list))
            },
            move |s, switched| {
                let Some((res, list)) = switched else {
                    return false;
                };
                if s.output_choice.load(Ordering::Acquire) != choice {
                    return false;
                }
                s.switching_output = None;
                let lost = s.output_lost.swap(0, Ordering::AcqRel) == s.play_seq;
                match res {
                    Ok(()) => {
                        s.output_error = None;
                        if lost && s.now.is_some() {
                            s.reopen_lost_song();
                        }
                        if seq != s.outputs_seq {
                            // Another request went out meanwhile, and may have come too early.
                            s.refresh_output_devices();
                        } else if let Some(devices) = list {
                            s.output_devices = Load::Ready(devices);
                        }
                        // The next song may need another rendition here too.
                        s.prefetch();
                    }
                    Err(e) => {
                        s.output_error = Some(crate::i18n::error(&e));
                        // Moving the song reopens it, so it stopped, as after a failed seek.
                        if play == s.play_seq && s.now.is_some() {
                            s.fail_playback(Some(crate::i18n::error(&e)));
                        }
                    }
                }
                true
            },
        );
    }

    /// Starts the song again that an earlier output switch stopped.
    fn reopen_lost_song(&mut self) {
        if self.is_playing() {
            let pos = self.progress.position_ms(self.clock).max(0.0);
            self.open_current_at(pos as u64);
        } else {
            // A paused song stays silent. Play opens it again, not a stream that is gone.
            self.fail_playback(None);
        }
    }

    pub fn open_equalizer(&mut self) {
        self.output_picker_open = false;
        self.quality_popover_open = false;
        self.menu = None;
        self.playlist_menu = None;
        self.info_sheet = None;
        self.eq_preset_menu_open = false;
        self.eq_param_selected = self
            .eq_param_selected
            .min(self.equalizer.parametric.len().saturating_sub(1));
        self.eq_open = true;
    }

    pub fn close_equalizer(&mut self) {
        self.eq_open = false;
        self.eq_preset_menu_open = false;
        self.eq_drag = None;
        self.eq_profile_notice = None;
    }

    pub fn set_equalizer_mode(&mut self, mode: EqualizerMode) {
        if self.equalizer.mode == mode {
            return;
        }
        // Entering the parametric editor for the first time carries over a shaped 10-band
        // curve instead of dropping it.
        if mode == EqualizerMode::Parametric
            && self.equalizer.parametric.is_empty()
            && self.equalizer.bands.iter().any(|g| g.abs() > 0.0)
        {
            let bands = self.equalizer.bands;
            for (&frequency, &gain) in EQ_BANDS_HZ.iter().zip(&bands) {
                let _ = self.equalizer.parametric.push(ParamFilter {
                    enabled: true,
                    kind: ParamFilterKind::Peak,
                    frequency: frequency as f32,
                    gain,
                    q: EQ_BAND_Q as f32,
                });
            }
        }
        self.equalizer.mode = mode;
        self.eq_preset_menu_open = false;
        self.eq_profile_notice = None;
        self.eq_param_selected = self
            .eq_param_selected
            .min(self.equalizer.parametric.len().saturating_sub(1));
        self.commit_equalizer();
    }

    pub fn add_equalizer_filter(&mut self) -> bool {
        if !self.equalizer.parametric.push(ParamFilter::default()) {
            return false;
        }
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.eq_param_selected = self.equalizer.parametric.len() - 1;
        self.eq_profile_notice = None;
        self.commit_equalizer();
        true
    }

    pub fn remove_equalizer_filter(&mut self, index: usize) -> bool {
        if self.equalizer.parametric.remove(index).is_none() {
            return false;
        }
        self.eq_param_selected = self
            .eq_param_selected
            .min(self.equalizer.parametric.len().saturating_sub(1));
        self.equalizer.enabled = true;
        self.eq_profile_notice = None;
        self.commit_equalizer();
        true
    }

    pub fn set_equalizer_filter_kind(&mut self, index: usize, kind: ParamFilterKind) {
        let Some(filter) = self.equalizer.parametric.get_mut(index) else {
            return;
        };
        let mut updated = *filter;
        updated.kind = kind;
        *filter = updated.sane();
        self.eq_param_selected = index;
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.eq_profile_notice = None;
        self.commit_equalizer();
    }

    pub fn set_equalizer_filter_enabled(&mut self, index: usize, enabled: bool) {
        let Some(filter) = self.equalizer.parametric.get_mut(index) else {
            return;
        };
        filter.enabled = enabled;
        self.eq_param_selected = index;
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.eq_profile_notice = None;
        self.commit_equalizer();
    }

    pub fn set_equalizer_filter_frequency_preview(&mut self, index: usize, frequency: f32) {
        let Some(filter) = self.equalizer.parametric.get_mut(index) else {
            return;
        };
        let mut updated = *filter;
        updated.frequency = frequency;
        *filter = updated.sane();
        self.equalizer.mode = EqualizerMode::Parametric;
        self.eq_param_selected = index;
    }

    pub fn set_equalizer_filter_gain_preview(&mut self, index: usize, gain: f32) {
        let Some(filter) = self.equalizer.parametric.get_mut(index) else {
            return;
        };
        let mut updated = *filter;
        updated.gain = gain;
        *filter = updated.sane();
        self.equalizer.mode = EqualizerMode::Parametric;
        self.eq_param_selected = index;
    }

    pub fn set_equalizer_filter_q_preview(&mut self, index: usize, q: f32) {
        let Some(filter) = self.equalizer.parametric.get_mut(index) else {
            return;
        };
        let mut updated = *filter;
        updated.q = q;
        *filter = updated.sane();
        self.equalizer.mode = EqualizerMode::Parametric;
        self.eq_param_selected = index;
    }

    /// Commits the filter edited by a pointer drag or keyboard step.
    pub fn commit_equalizer_filter(&mut self) {
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.commit_equalizer();
    }

    pub fn apply_equalizer_profile(&mut self, profile: EqProfile) {
        let count = profile.filters.len();
        let skipped = profile.skipped;
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.equalizer.auto_preamp = false;
        self.equalizer.preamp = profile.preamp_db.clamp(EQ_PREAMP_MIN_DB, EQ_PREAMP_MAX_DB);
        self.equalizer.parametric = profile.filters;
        self.eq_param_selected = 0;
        self.eq_preset_menu_open = false;
        self.eq_profile_notice = Some((
            if skipped > 0 {
                tr!(
                    "sound.eq_profile_imported_skipped",
                    count = count,
                    skipped = skipped
                )
                .to_string()
            } else if count == 0 {
                tr!("sound.eq_profile_empty").to_string()
            } else {
                tr!("sound.eq_profile_imported", count = count).to_string()
            },
            false,
        ));
        self.commit_equalizer();
    }

    pub fn paste_equalizer_profile(&mut self, text: &str) {
        match crate::eq_profile::parse_bounded_text(text) {
            Ok(profile) => self.apply_equalizer_profile(profile),
            Err(err) => self.eq_profile_notice = Some((eq_profile_error(err), true)),
        }
    }

    pub fn import_equalizer_profile_file(&mut self, handle: rune::FileHandle) {
        self.eq_profile_notice = None;
        self.spawn(
            "import equalizer profile",
            move |_be| crate::eq_profile::read_profile_handle(&handle),
            |s, result| {
                match result {
                    Ok(profile) => s.apply_equalizer_profile(profile),
                    Err(err) => s.eq_profile_notice = Some((eq_profile_error(err), true)),
                }
                true
            },
        );
    }

    pub fn set_equalizer_enabled(&mut self, enabled: bool) {
        if self.equalizer.enabled == enabled {
            return;
        }
        self.equalizer.enabled = enabled;
        self.commit_equalizer();
    }

    pub fn select_equalizer_preset(&mut self, preset: EqualizerPreset) {
        self.equalizer.apply_preset(preset);
        self.equalizer.enabled = true;
        self.eq_preset_menu_open = false;
        self.commit_equalizer();
    }

    /// Sample rate of the active playback stream, or `None` when no stream is active.
    fn active_sample_rate(&self) -> Option<u32> {
        if !matches!(
            self.status.state,
            lyra_core::PlayerState::Playing | lyra_core::PlayerState::Paused
        ) {
            return None;
        }
        self.quality.as_ref().and_then(|q| q.sample_rate)
    }

    pub fn equalizer_preamp_db(&self) -> f32 {
        match self.active_sample_rate() {
            Some(rate) => self.equalizer.preamp_db_for_rate(rate),
            None => self.equalizer.preamp_db(),
        }
    }

    pub fn set_equalizer_auto_preamp(&mut self, auto: bool) {
        let rate = self.active_sample_rate();
        self.equalizer.set_auto_preamp_for_rate(auto, rate);
        self.commit_equalizer();
    }

    pub fn set_equalizer_preamp_preview(&mut self, db: f32) {
        self.equalizer.auto_preamp = false;
        self.equalizer.preamp = (db.clamp(EQ_PREAMP_MIN_DB, EQ_PREAMP_MAX_DB) * 2.0).round() / 2.0;
    }

    pub fn set_equalizer_band_preview(&mut self, band: usize, db: f32) {
        if let Some(slot) = self.equalizer.bands.get_mut(band) {
            *slot = (db.clamp(-12.0, 12.0) * 2.0).round() / 2.0;
            self.equalizer.preset = EqualizerPreset::Custom;
        }
    }

    pub fn reset_equalizer(&mut self) {
        self.equalizer.auto_preamp = true;
        self.equalizer.preamp = 0.0;
        self.equalizer.apply_preset(EqualizerPreset::Flat);
        self.equalizer.parametric.clear();
        self.eq_param_selected = 0;
        self.eq_profile_notice = None;
        self.commit_equalizer();
    }

    pub fn commit_equalizer(&mut self) {
        self.save_soon();
        let eq = self.equalizer.clone();
        self.spawn(
            "set equalizer",
            move |be| be.playback.set_equalizer(&eq),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("equalizer update failed: {e}");
                }
                false
            },
        );
    }

    /// Opens the Get Info sheet for `track`, immediately displaying everything Lyra already
    /// holds and enriching composer/ISRC/release metadata from the catalog if missing.
    pub fn open_track_info(&mut self, mut track: Track) {
        self.menu = None;
        self.playlist_menu = None;
        self.output_picker_open = false;
        self.quality_popover_open = false;
        self.eq_open = false;
        self.apply_cached_track_ids(&mut track);

        let mut album_tracks = None;
        let mut album_copyright = None;
        if let Some(aid) = track.album_id.as_deref()
            && let Some(album) = self.albums.get(aid).and_then(Load::ready)
        {
            if !album.tracks.is_empty() {
                album_tracks = Some(album.tracks.len());
            }
            if track.genre.is_none() {
                track.genre = album.genre.clone();
            }
            if track.release_date.is_none() {
                track.release_date = album
                    .release_date
                    .clone()
                    .or_else(|| album.release_year.map(|y| y.to_string()));
            }
            album_copyright = album.copyright.clone();
        }
        self.want_art(track.artwork.as_ref(), crate::art::SMALL);

        let needs_enrich = !self.offline_mode
            && super::is_catalog_song_id(&track.id)
            && (track.composer.is_none()
                || track.isrc.is_none()
                || track.genre.is_none()
                || track.release_date.is_none()
                || track.artist_id.is_none()
                || track.album_id.is_none());
        let id = track.id.clone();
        self.info_sheet = Some(TrackInfoSheet {
            track,
            loading: needs_enrich,
            album_tracks,
            album_copyright,
        });

        if needs_enrich {
            self.spawn(
                "track info",
                move |be| (id.clone(), be.catalog.song(&id)),
                |s, (id, res)| {
                    if let Ok(full) = &res {
                        s.remember_track_ids(&id, full);
                    }
                    let Some(sheet) = &mut s.info_sheet else {
                        return false;
                    };
                    if sheet.track.id != id {
                        return false;
                    }
                    sheet.loading = false;
                    if let Ok(full) = res {
                        let t = &mut sheet.track;
                        t.artist_id = t.artist_id.take().or(full.artist_id);
                        t.album_id = t.album_id.take().or(full.album_id);
                        t.composer = t.composer.take().or(full.composer);
                        t.genre = t.genre.take().or(full.genre);
                        t.release_date = t.release_date.take().or(full.release_date);
                        t.isrc = t.isrc.take().or(full.isrc);
                        t.track_number = t.track_number.or(full.track_number);
                        t.disc_number = t.disc_number.or(full.disc_number);
                    }
                    true
                },
            );
        }
    }

    pub fn close_track_info(&mut self) {
        self.info_sheet = None;
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::{EqualizerMode, EqualizerPreset, ParamFilterKind, Track};

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    #[test]
    fn a_quality_chosen_while_paused_applies_when_the_song_goes_on() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.play_album("album-0", crate::queue::Start::Play);
        let play = s.play_seq;
        s.toggle_play();
        s.set_quality(QualityPref::High);
        assert_eq!(s.play_seq, play, "a paused song stays silent");
        s.toggle_play();
        assert_eq!(s.play_seq, play + 1);
        s.toggle_play();
        s.toggle_play();
        assert_eq!(s.play_seq, play + 1, "only once");
    }

    #[test]
    fn sound_settings_persist_and_drive_mock_playback() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;

        // Output device picker lists mock sinks and switches live.
        s.toggle_output_picker();
        assert!(s.output_picker_open);
        let devices = s.output_devices.ready().expect("mock devices");
        let active = |s: &Lyra| {
            let devices = s.output_devices.ready().unwrap();
            let on: Vec<_> = devices.iter().filter(|d| d.active).collect();
            assert_eq!(on.len(), 1, "one active output");
            on[0].id.clone()
        };
        let default = devices
            .iter()
            .find(|d| d.system_default)
            .unwrap()
            .id
            .clone();
        let target = devices
            .iter()
            .find(|d| !d.system_default)
            .unwrap()
            .id
            .clone();
        assert_eq!(active(&s), default);
        s.select_output_device(target.clone());
        assert_eq!(s.output_device.as_deref(), Some(target.as_str()));
        assert_eq!(active(&s), target);
        let live = s.be.playback.output_devices().unwrap();
        assert!(live.iter().any(|d| d.id == target && d.active));

        // Following the system default again ("") clears the pinned output ID.
        s.select_output_device(String::new());
        assert!(s.output_device.is_none());
        assert_eq!(active(&s), default);

        // Switch back to the pinned target so Saved round-trip below covers Some(...).
        s.select_output_device(target.clone());
        assert_eq!(s.output_device.as_deref(), Some(target.as_str()));

        // Equalizer preset, band edit, reset and disable.
        s.open_equalizer();
        assert!(s.eq_open);
        assert!(!s.output_picker_open);
        s.select_equalizer_preset(EqualizerPreset::Jazz);
        assert!(s.equalizer.enabled);
        assert_eq!(s.equalizer.preset, EqualizerPreset::Jazz);
        assert_eq!(s.equalizer.bands, EqualizerPreset::Jazz.bands());

        s.set_equalizer_band_preview(0, 9.3);
        assert_eq!(s.equalizer.preset, EqualizerPreset::Custom);
        assert_eq!(s.equalizer.bands[0], 9.5);
        s.set_equalizer_preamp_preview(18.0);
        assert!(!s.equalizer.auto_preamp);
        assert_eq!(s.equalizer.preamp_db(), 12.0);
        s.commit_equalizer();

        // Round-trip Saved serialization.
        let saved = Saved {
            output_device: s.output_device.clone(),
            equalizer: s.equalizer.clone(),
            ..Saved::default()
        };
        let json = serde_json::to_string(&saved).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.output_device, saved.output_device);
        assert_eq!(back.equalizer, saved.equalizer);

        s.reset_equalizer();
        assert_eq!(s.equalizer.preset, EqualizerPreset::Flat);
        assert!(s.equalizer.auto_preamp);
        assert_eq!(s.equalizer.preamp_db(), 0.0);
        assert_eq!(s.equalizer.bands, [0.0; 10]);

        s.set_equalizer_enabled(false);
        assert!(!s.equalizer.enabled);
    }

    #[test]
    fn get_info_sheet_enriches_missing_metadata_from_catalog() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.load_album("album-0");
        let full = s.albums["album-0"].ready().unwrap().tracks[0].clone();
        assert!(full.composer.is_some());
        assert!(full.isrc.is_some());

        // Start from a sparse track lacking composer & ISRC; open_track_info enriches it.
        let sparse = Track {
            composer: None,
            isrc: None,
            genre: None,
            release_date: None,
            ..full.clone()
        };
        s.open_track_info(sparse);
        let sheet = s.info_sheet.as_ref().expect("info sheet open");
        assert!(!sheet.loading);
        assert_eq!(sheet.track.composer, full.composer);
        assert_eq!(sheet.track.isrc, full.isrc);
        assert_eq!(sheet.track.genre, full.genre);
        assert_eq!(sheet.track.release_date, full.release_date);
        assert_eq!(sheet.album_tracks, Some(10));
        assert!(sheet.album_copyright.is_some());

        s.close_track_info();
        assert!(s.info_sheet.is_none());
    }

    #[test]
    fn toggle_dolby_atmos_reopens_atmos_tracks_and_falls_back_for_stereo() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.pref = QualityPref::Lossless;

        let mut atmos_track = Track {
            id: "atmos-1".into(),
            title: "Spatial Song".into(),
            duration_ms: 180_000,
            ..Track::default()
        };
        atmos_track.traits.atmos = true;
        atmos_track.traits.lossless = true;

        let mut stereo_track = Track {
            id: "stereo-1".into(),
            title: "Stereo Song".into(),
            duration_ms: 180_000,
            ..Track::default()
        };
        stereo_track.traits.lossless = true;

        s.play_tracks(
            vec![atmos_track, stereo_track],
            crate::queue::Start::Track(0),
        );
        assert!(s.quality.as_ref().unwrap().is_lossless());

        s.toggle_dolby_atmos();
        assert!(s.dolby_atmos);
        assert!(s.quality.as_ref().unwrap().is_atmos());
        assert!(!s.quality.as_ref().unwrap().spatial);

        // Enabling Headphone Spatial Audio reopens the active Atmos track with binaural HRTF.
        s.set_spatial_audio(SpatialMode::On);
        assert!(s.quality.as_ref().unwrap().spatial);
        assert_eq!(
            s.quality.as_ref().unwrap().channels_label(),
            Some("7.1.4 → Binaural")
        );
        s.set_spatial_audio(SpatialMode::Off);
        assert!(!s.quality.as_ref().unwrap().spatial);

        // "Only with surround or Spatial Audio" plays Lossless in stereo and Atmos on headphones.
        s.toggle_atmos_spatial_only();
        assert!(s.quality.as_ref().unwrap().is_lossless());
        s.set_spatial_audio(SpatialMode::On);
        assert!(s.quality.as_ref().unwrap().spatial);
        s.set_spatial_audio(SpatialMode::Off);
        assert!(s.quality.as_ref().unwrap().is_lossless());
        s.toggle_atmos_spatial_only();
        assert!(s.quality.as_ref().unwrap().is_atmos());

        // Non-Atmos track falls back to the selected stereo quality.
        s.next();
        assert!(s.quality.as_ref().unwrap().is_lossless());

        // Toggling Atmos back off returns an Atmos-capable track to Lossless.
        s.prev();
        assert!(s.quality.as_ref().unwrap().is_atmos());
        s.toggle_dolby_atmos();
        assert!(!s.dolby_atmos);
        assert!(s.quality.as_ref().unwrap().is_lossless());
    }

    #[test]
    fn toggle_apple_binaural_reopens_headphone_atmos_and_respects_spatial_off() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.pref = QualityPref::Lossless;
        let mut atmos_track = Track {
            id: "atmos-binaural".into(),
            title: "Spatial Song".into(),
            duration_ms: 180_000,
            ..Track::default()
        };
        atmos_track.traits.atmos = true;
        atmos_track.traits.lossless = true;
        s.play_tracks(vec![atmos_track], crate::queue::Start::Track(0));
        s.toggle_dolby_atmos();
        s.set_spatial_audio(SpatialMode::On);
        assert!(s.quality.as_ref().unwrap().is_atmos());
        assert!(s.quality.as_ref().unwrap().spatial);

        s.toggle_apple_binaural();
        assert!(s.apple_binaural);
        assert!(s.playback_pref().apple_binaural);
        let q = s.quality.as_ref().unwrap();
        assert_eq!(q.codec, "aac");
        assert_eq!(q.bitrate_kbps, Some(256));
        assert!(q.spatial && q.is_binaural());
        assert_eq!(q.channels_label(), Some("Binaural"));
        assert!(!q.is_atmos());

        // Spatial Off falls back to the existing native Atmos path (downmixed stereo).
        s.set_spatial_audio(SpatialMode::Off);
        let q = s.quality.as_ref().unwrap();
        assert!(q.is_atmos() && !q.spatial);

        // On again resumes Apple's binaural mix; turning it off restores local HRTF.
        s.set_spatial_audio(SpatialMode::On);
        assert!(s.quality.as_ref().unwrap().is_binaural());
        s.toggle_apple_binaural();
        assert!(!s.apple_binaural);
        assert!(s.quality.as_ref().unwrap().is_atmos());
        assert!(s.quality.as_ref().unwrap().spatial);

        // Bit-perfect output bypasses the feature without changing the saved toggle.
        s.toggle_apple_binaural();
        assert!(s.apple_binaural && s.playback_pref().apple_binaural);
        let exact = s.playback_pref().with_bit_perfect(true);
        assert!(!exact.apple_binaural && !exact.dolby_atmos);
        assert!(s.apple_binaural);
    }

    #[test]
    fn transition_mode_actions_clamp_remember_and_forward_to_backend() {
        let mock_pb = std::sync::Arc::new(lyra_core::mock::MockPlayback::default());
        let mut s = Lyra::new(Backend::with_playback(mock_pb.clone()), Saved::default());
        s.sync = true;

        assert_eq!(s.transition_mode, TransitionMode::Gapless);
        s.set_crossfade_secs(6.5);
        assert_eq!(
            s.transition_mode,
            TransitionMode::Crossfade {
                secs: 6.5,
                preserve_albums: true,
            }
        );
        assert_eq!(mock_pb.transition_mode(), s.transition_mode);

        s.toggle_crossfade_preserve_albums();
        assert_eq!(
            s.transition_mode,
            TransitionMode::Crossfade {
                secs: 6.5,
                preserve_albums: false,
            }
        );
        assert_eq!(mock_pb.transition_mode(), s.transition_mode);

        s.set_transition_mode(TransitionMode::AutoMix);
        assert_eq!(s.transition_mode, TransitionMode::AutoMix);
        assert_eq!(mock_pb.transition_mode(), TransitionMode::AutoMix);
        // Remembers previous crossfade settings for when user switches back.
        assert_eq!(s.crossfade_secs, 6.5);
        assert!(!s.crossfade_preserve_albums);

        s.set_crossfade_secs(99.0);
        assert_eq!(
            mock_pb.transition_mode(),
            TransitionMode::Crossfade {
                secs: lyra_core::MAX_CROSSFADE_SECS,
                preserve_albums: false,
            }
        );
    }

    #[test]
    fn loudness_norm_and_sing_along_actions_forward_to_playback_backend() {
        let mock_pb = std::sync::Arc::new(lyra_core::mock::MockPlayback::default());
        let saved = Saved {
            loudness_norm: LoudnessSettings {
                enabled: true,
                target_lufs: -18.0,
            },
            sing_along: SingAlongSettings {
                enabled: true,
                vocal_level: 0.25,
            },
            ..Saved::default()
        };
        let mut s = Lyra::new(Backend::with_playback(mock_pb.clone()), saved);
        s.sync = true;
        s.restore_audio_prefs();
        assert_eq!(
            mock_pb.loudness_norm(),
            LoudnessSettings {
                enabled: true,
                target_lufs: -18.0,
            }
        );
        assert_eq!(
            mock_pb.sing_along(),
            SingAlongSettings {
                enabled: true,
                vocal_level: 0.25,
            }
        );

        s.set_loudness_target_lufs(-14.0);
        assert_eq!(s.loudness_norm.target_lufs, -14.0);
        assert_eq!(mock_pb.loudness_norm().target_lufs, -14.0);

        s.toggle_loudness_norm();
        assert!(!s.loudness_norm.enabled);
        assert!(!mock_pb.loudness_norm().enabled);

        s.set_sing_along_vocal_level_preview(0.42);
        assert!((s.sing_along.vocal_level - 0.42).abs() < 1e-4);
        assert!((mock_pb.sing_along().vocal_level - 0.42).abs() < 1e-4);

        s.set_sing_along_vocal_level(0.0);
        assert_eq!(s.sing_along.vocal_level, 0.0);
        assert_eq!(mock_pb.sing_along().vocal_level, 0.0);

        s.toggle_sing_along();
        assert!(!s.sing_along.enabled);
        assert!(!mock_pb.sing_along().enabled);

        // Switching on keeps a chosen level, but never starts at full vocals.
        s.toggle_sing_along();
        assert_eq!(mock_pb.sing_along().vocal_level, 0.0);
        s.set_sing_along_vocal_level(1.0);
        s.toggle_sing_along();
        s.toggle_sing_along();
        assert!(mock_pb.sing_along().enabled);
        assert_eq!(s.sing_along.vocal_level, DEFAULT_VOCAL_LEVEL);
        assert_eq!(mock_pb.sing_along().vocal_level, DEFAULT_VOCAL_LEVEL);
    }

    #[test]
    fn quality_popover_toggles_coordinates_popovers_and_opens_settings() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;

        // Without an active stream quality, toggling is a no-op.
        s.toggle_quality_popover();
        assert!(!s.quality_popover_open);

        // Once streaming quality is present, toggling opens the popover and loads devices.
        s.quality = Some(lyra_core::StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(192_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        });
        s.toggle_quality_popover();
        assert!(s.quality_popover_open);
        assert!(s.output_devices.ready().is_some());

        // Opening the output picker closes the quality popover, and vice versa.
        s.toggle_output_picker();
        assert!(s.output_picker_open);
        assert!(!s.quality_popover_open);

        s.toggle_quality_popover();
        assert!(s.quality_popover_open);
        assert!(!s.output_picker_open);

        // Opening Audio Quality settings closes the popover, leaves fullscreen, and navigates.
        s.fullscreen = true;
        s.open_audio_quality_settings();
        assert!(!s.quality_popover_open);
        assert!(!s.fullscreen);
        assert_eq!(s.page, crate::app::Page::Settings);
    }
    #[test]
    fn parametric_filters_edit_import_persist_and_reset() {
        let mock_pb = std::sync::Arc::new(lyra_core::mock::MockPlayback::default());
        let mut s = Lyra::new(Backend::with_playback(mock_pb), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert_eq!(s.equalizer.mode, EqualizerMode::Parametric);
        assert!(s.equalizer.parametric.is_empty());

        assert!(s.add_equalizer_filter());
        assert_eq!(s.equalizer.parametric.len(), 1);
        assert!(s.equalizer.enabled);
        assert_eq!(s.eq_param_selected, 0);
        s.set_equalizer_filter_kind(0, ParamFilterKind::LowShelf);
        s.set_equalizer_filter_frequency_preview(0, 120.0);
        s.set_equalizer_filter_gain_preview(0, 18.0);
        s.set_equalizer_filter_q_preview(0, 0.55);
        s.commit_equalizer_filter();
        let filter = *s.equalizer.parametric.get(0).unwrap();
        assert_eq!(filter.kind, ParamFilterKind::LowShelf);
        assert_eq!(filter.frequency, 120.0);
        assert_eq!(filter.gain, 18.0);
        assert_eq!(filter.q, 0.55);

        s.set_equalizer_filter_kind(0, ParamFilterKind::HighPass);
        let filter = *s.equalizer.parametric.get(0).unwrap();
        assert_eq!(filter.kind, ParamFilterKind::HighPass);
        // Gain stays stored while hidden for a no-gain kind, so switching back preserves it.
        assert_eq!(filter.gain, 18.0);

        s.set_equalizer_filter_enabled(0, false);
        assert!(!s.equalizer.parametric.get(0).unwrap().enabled);
        s.set_equalizer_filter_enabled(0, true);
        assert!(s.equalizer.parametric.get(0).unwrap().enabled);

        // Capacity is fixed at 24 filters.
        while s.add_equalizer_filter() {}
        assert_eq!(
            s.equalizer.parametric.len(),
            lyra_core::EQ_PARAM_MAX_FILTERS
        );
        assert_eq!(s.eq_param_selected, lyra_core::EQ_PARAM_MAX_FILTERS - 1);
        assert!(s.remove_equalizer_filter(0));
        assert_eq!(
            s.equalizer.parametric.len(),
            lyra_core::EQ_PARAM_MAX_FILTERS - 1
        );

        // Saved round-trip keeps mode and filters.
        let saved = Saved {
            equalizer: s.equalizer.clone(),
            ..Saved::default()
        };
        let json = serde_json::to_string(&saved).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.equalizer.mode, EqualizerMode::Parametric);
        assert_eq!(back.equalizer.parametric, s.equalizer.parametric);

        // Paste an APO/AutoEq profile with preamp, a disabled line, and an unsupported line.
        let profile = "Preamp: -4.5 dB\r\n\
            Filter 1: OFF PK Fc 2000 Hz Gain 3 dB Q 2\r\n\
            Filter 2: ON HPQ Fc 30 Hz Q 0.7\r\n\
            Channel: L\r\n";
        s.paste_equalizer_profile(profile);
        assert_eq!(s.equalizer.parametric.len(), 2);
        assert!(!s.equalizer.parametric.get(0).unwrap().enabled);
        assert_eq!(
            s.equalizer.parametric.get(1).unwrap().kind,
            ParamFilterKind::HighPass
        );
        assert!(!s.equalizer.auto_preamp);
        assert_eq!(s.equalizer.preamp, -4.5);
        assert!(s.equalizer.enabled);
        let (notice, is_error) = s.eq_profile_notice.clone().expect("import notice");
        assert!(!is_error);
        assert!(notice.contains('2') && notice.contains('1'), "{notice}");

        // Malformed text and oversized pastes are rejected without replacing the curve.
        let before = s.equalizer.parametric;
        s.paste_equalizer_profile("Title: song\nArtist: nobody\n");
        assert!(
            s.eq_profile_notice
                .as_ref()
                .is_some_and(|(_, error)| *error)
        );
        assert_eq!(s.equalizer.parametric, before);
        let huge = "#".repeat(lyra_core::EQ_PROFILE_MAX_BYTES + 1);
        s.paste_equalizer_profile(&huge);
        assert!(
            s.eq_profile_notice
                .as_ref()
                .is_some_and(|(_, error)| *error)
        );
        assert_eq!(s.equalizer.parametric, before);

        // File picker path uses the same bounded parser.
        s.import_equalizer_profile_file(rune::FileHandle::from_bytes(
            "headphone.txt",
            b"Preamp: -2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 4 dB Q 0.7\n".to_vec(),
        ));
        assert_eq!(s.equalizer.parametric.len(), 1);
        assert_eq!(s.equalizer.preamp, -2.0);
        assert_eq!(
            s.equalizer.parametric.get(0).unwrap().kind,
            ParamFilterKind::LowShelf
        );
        assert!(
            s.eq_profile_notice
                .as_ref()
                .is_some_and(|(_, error)| !*error)
        );
        s.import_equalizer_profile_file(rune::FileHandle::from_bytes(
            "bad.txt",
            b"not a profile".to_vec(),
        ));
        assert!(
            s.eq_profile_notice
                .as_ref()
                .is_some_and(|(_, error)| *error)
        );

        // Reset clears both curves.
        s.reset_equalizer();
        assert!(s.equalizer.parametric.is_empty());
        assert_eq!(s.equalizer.bands, [0.0; 10]);
        assert!(s.equalizer.auto_preamp);

        // Entering parametric mode carries over a shaped 10-band curve.
        s.set_equalizer_mode(EqualizerMode::Graphic);
        s.select_equalizer_preset(EqualizerPreset::BassBooster);
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert_eq!(s.equalizer.parametric.len(), 10);
        assert_eq!(s.equalizer.parametric.get(0).unwrap().gain, 5.0);
    }
}
