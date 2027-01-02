//! Audio quality, output device picker, equalizer, and Song "Get Info" sheet.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use lyra_core::{
    DEFAULT_VOCAL_LEVEL, EQ_BAND_Q, EQ_BANDS_HZ, EQ_PREAMP_MAX_DB, EQ_PREAMP_MIN_DB, EqProfile,
    EqualizerMode, EqualizerPreset, EqualizerSettings, LoudnessSettings, ParamEq, ParamFilter,
    ParamFilterKind, Playback, QualityPref, SingAlongSettings, SpatialMode, Track, TransitionMode,
};
use serde::{Deserialize, Serialize};

use super::{Load, Lyra};

/// State of the Song "Get Info" sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackInfoSheet {
    pub track: Track,
    pub loading: bool,
    pub album_tracks: Option<usize>,
    pub album_copyright: Option<String>,
}

/// Which numeric cell of a parametric filter is being edited inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqNumericField {
    Frequency,
    Gain,
    Q,
}

/// In-progress typed edit of one parametric filter cell.
#[derive(Clone, Debug, PartialEq)]
pub struct EqNumericDraft {
    pub index: usize,
    pub field: EqNumericField,
    pub text: String,
    pub original: f32,
}

/// Longest name kept for a user-saved equalizer preset, in characters.
pub const EQ_NAMED_PRESET_NAME_MAX: usize = 48;
/// Most user-saved equalizer presets kept.
pub const EQ_NAMED_PRESET_MAX: usize = 32;

/// A named, user-saved parametric equalizer curve with its preamp mode.
///
/// The graphic 10-band curve is stored separately in [`lyra_core::EqualizerSettings`] and is
/// left untouched when a named preset is loaded.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawNamedEqPreset")]
pub struct NamedEqPreset {
    pub name: String,
    pub parametric: ParamEq,
    /// Manual preamp in dB, used while `auto_preamp` is off.
    pub preamp: f32,
    /// Lower the level automatically to make room for boosts.
    pub auto_preamp: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawNamedEqPreset {
    name: String,
    parametric: ParamEq,
    preamp: f32,
    auto_preamp: bool,
}

impl From<RawNamedEqPreset> for NamedEqPreset {
    fn from(raw: RawNamedEqPreset) -> Self {
        let mut preset = Self {
            name: raw.name,
            parametric: raw.parametric,
            preamp: raw.preamp,
            auto_preamp: raw.auto_preamp,
        };
        preset.sanitize();
        preset
    }
}

impl NamedEqPreset {
    fn sanitize(&mut self) {
        self.name = bounded_eq_preset_name(&self.name);
        self.preamp = clamp_eq_preamp(self.preamp);
        let filters = self.parametric;
        self.parametric = ParamEq::default();
        let _ = self.parametric.replace_from(filters.as_slice());
    }
}

fn bounded_eq_preset_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= EQ_NAMED_PRESET_NAME_MAX {
        trimmed.to_owned()
    } else {
        trimmed
            .chars()
            .take(EQ_NAMED_PRESET_NAME_MAX)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }
}

fn clamp_eq_preamp(db: f32) -> f32 {
    lyra_core::clamp_eq_preamp_db(db)
}

/// Trims names, drops blank entries, keeps the newest of duplicate names, clamps values and
/// bounds the list to [`EQ_NAMED_PRESET_MAX`].
pub(crate) fn sanitize_named_eq_presets(presets: Vec<NamedEqPreset>) -> Vec<NamedEqPreset> {
    let mut clean: Vec<NamedEqPreset> = Vec::new();
    for mut preset in presets {
        preset.sanitize();
        if preset.name.is_empty() {
            continue;
        }
        if let Some(index) = clean
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(&preset.name))
        {
            clean[index] = preset;
        } else if clean.len() < EQ_NAMED_PRESET_MAX {
            clean.push(preset);
        }
    }
    clean
}

/// Held while the output changes: one change at a time.
static SWITCHING: Mutex<()> = Mutex::new(());

/// Serializes live equalizer updates and folds delayed workers onto the newest curve.
///
/// A preview drag can spawn many workers and `rune::task` may run them in any order. Each worker
/// applies only the latest published curve while holding the apply lock, so an older preview or
/// startup restore can neither interleave with nor replace a newer preview or release commit.
#[derive(Default)]
pub(super) struct EqDispatch {
    latest: Mutex<EqDispatchState>,
    /// Sequence last applied to the backend. Held across the call so updates serialize.
    applied: Mutex<u64>,
}

#[derive(Default)]
struct EqDispatchState {
    next_seq: u64,
    latest: Option<(u64, EqualizerSettings)>,
}

impl EqDispatch {
    fn publish(&self, eq: EqualizerSettings) {
        let mut state = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        state.next_seq += 1;
        state.latest = Some((state.next_seq, eq));
    }

    /// Applies the newest published curve unless a worker already applied it.
    fn apply_latest(&self, playback: &dyn Playback) -> lyra_core::Result<()> {
        let mut applied = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        let latest = {
            let state = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            state.latest.clone()
        };
        let Some((seq, eq)) = latest else {
            return Ok(());
        };
        if seq <= *applied {
            return Ok(());
        }
        let result = playback.set_equalizer(&eq);
        if result.is_ok() {
            *applied = seq;
        }
        result
    }
}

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
        let eq_dispatch = Arc::clone(&self.eq_dispatch);
        let restore_eq = eq.enabled;
        if restore_eq {
            eq_dispatch.publish(eq);
        }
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
                if restore_eq {
                    let _ = eq_dispatch.apply_latest(&*be.playback);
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

    /// Copies [`Self::eq_preset_name`] into the owned Rune text model when code changes it.
    pub(crate) fn sync_eq_preset_name_input(&mut self) {
        if self.eq_preset_name_input.text != self.eq_preset_name {
            let name = self.eq_preset_name.clone();
            self.eq_preset_name_input.replace_text(name);
        }
    }

    /// Sets the preset name in both the plain string and its owned Rune text model.
    pub(crate) fn set_eq_preset_name(&mut self, name: impl Into<String>) {
        self.eq_preset_name = name.into();
        self.sync_eq_preset_name_input();
    }

    pub fn open_equalizer(&mut self) {
        self.output_picker_open = false;
        self.quality_popover_open = false;
        self.menu = None;
        self.playlist_menu = None;
        self.info_sheet = None;
        self.eq_preset_menu_open = false;
        self.eq_numeric_draft = None;
        self.sync_eq_preset_name_input();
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
        self.eq_numeric_draft = None;
    }

    pub fn set_equalizer_mode(&mut self, mode: EqualizerMode) {
        if self.equalizer.mode == mode {
            return;
        }
        self.eq_numeric_draft = None;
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
        self.eq_numeric_draft = None;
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
        self.eq_numeric_draft = None;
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
        self.eq_numeric_draft = None;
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

    /// Updates a parametric point's frequency and gain together during a pointer drag and sends
    /// the curve to live audio. Call [`Self::commit_equalizer_filter`] on release.
    pub fn preview_parametric_point(&mut self, index: usize, frequency: f32, gain: f32) {
        let Some(filter) = self.equalizer.parametric.get_mut(index) else {
            return;
        };
        let mut updated = *filter;
        updated.frequency = frequency;
        updated.gain = gain;
        *filter = updated.sane();
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.eq_param_selected = index;
        self.send_equalizer_live();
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
        self.equalizer.preamp = clamp_eq_preamp(profile.preamp_db);
        self.equalizer.parametric = profile.filters;
        self.eq_numeric_draft = None;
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

    /// Saves the current parametric curve and preamp mode under the trimmed
    /// [`Self::eq_preset_name`]. A duplicate name (case-insensitive after trimming) replaces
    /// the existing preset in place. Returns false for a blank name or when the bounded list
    /// already holds [`EQ_NAMED_PRESET_MAX`] presets.
    pub fn save_named_eq_preset(&mut self) -> bool {
        let name = bounded_eq_preset_name(&self.eq_preset_name);
        if name.is_empty() {
            return false;
        }
        let mut preset = NamedEqPreset {
            name: name.clone(),
            parametric: self.equalizer.parametric,
            preamp: clamp_eq_preamp(self.equalizer.preamp),
            auto_preamp: self.equalizer.auto_preamp,
        };
        preset.sanitize();
        let at = self
            .eq_named_presets
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(&preset.name));
        if let Some(index) = at {
            self.eq_named_presets[index] = preset;
        } else if self.eq_named_presets.len() < EQ_NAMED_PRESET_MAX {
            self.eq_named_presets.push(preset);
        } else {
            return false;
        }
        self.set_eq_preset_name(name);
        self.save_soon();
        true
    }

    /// Applies a saved named parametric preset while leaving the graphic 10-band curve intact.
    pub fn load_named_eq_preset(&mut self, index: usize) {
        let Some(mut preset) = self.eq_named_presets.get(index).cloned() else {
            return;
        };
        preset.sanitize();
        if preset.name.is_empty() {
            return;
        }
        self.equalizer.mode = EqualizerMode::Parametric;
        self.equalizer.enabled = true;
        self.equalizer.auto_preamp = preset.auto_preamp;
        self.equalizer.preamp = preset.preamp;
        self.equalizer.parametric = preset.parametric;
        self.eq_numeric_draft = None;
        self.eq_param_selected = self
            .eq_param_selected
            .min(self.equalizer.parametric.len().saturating_sub(1));
        self.eq_preset_menu_open = false;
        self.eq_profile_notice = None;
        self.commit_equalizer();
    }

    /// Removes a saved named preset, if `index` is in range.
    pub fn delete_named_eq_preset(&mut self, index: usize) {
        if index < self.eq_named_presets.len() {
            self.eq_named_presets.remove(index);
            self.save_soon();
        }
    }

    /// Exports the parametric curve as an Equalizer APO profile with the effective preamp.
    pub fn export_equalizer_profile(&self) -> String {
        EqProfile {
            preamp_db: self.equalizer_preamp_db(),
            filters: self.equalizer.parametric,
            skipped: 0,
        }
        .write()
    }

    /// Sample rate the active playback stream is rendered at, for the equalizer preamp. A
    /// mixed-rate transition can render incoming playback at the active output rate while the
    /// source quality metadata keeps reporting its own rate, so prefer the live render rate and
    /// fall back to the reported stream quality and then the selected quality. `None` when no
    /// stream is active.
    pub fn active_sample_rate(&self) -> Option<u32> {
        if !matches!(
            self.status.state,
            lyra_core::PlayerState::Playing | lyra_core::PlayerState::Paused
        ) {
            return None;
        }
        self.status
            .render_sample_rate
            .filter(|rate| *rate > 0)
            .or_else(|| {
                self.status
                    .quality
                    .as_ref()
                    .and_then(|q| q.sample_rate)
                    .filter(|rate| *rate > 0)
            })
            .or_else(|| {
                self.quality
                    .as_ref()
                    .and_then(|q| q.sample_rate)
                    .filter(|rate| *rate > 0)
            })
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
        let inherited = db < EQ_PREAMP_MIN_DB && self.equalizer_preamp_db() < EQ_PREAMP_MIN_DB;
        self.equalizer.auto_preamp = false;
        // A manual takeover can inherit stronger attenuation than the sliders offer. Keep
        // trimming that inherited level relative until it re-enters the slider range, rather
        // than jumping up to the manual minimum on the first step or drag.
        let floor = if inherited {
            lyra_core::EQ_PREAMP_FLOOR_DB
        } else {
            EQ_PREAMP_MIN_DB
        };
        let next = clamp_eq_preamp(db).clamp(floor, EQ_PREAMP_MAX_DB);
        self.equalizer.preamp = (next * 2.0).round() / 2.0;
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
        self.eq_numeric_draft = None;
        self.eq_param_selected = 0;
        self.eq_profile_notice = None;
        self.commit_equalizer();
    }

    fn send_equalizer_live(&mut self) {
        let dispatch = Arc::clone(&self.eq_dispatch);
        dispatch.publish(self.equalizer.clone());
        self.spawn(
            "set equalizer",
            move |be| dispatch.apply_latest(&*be.playback),
            |_, res| {
                if let Err(e) = res {
                    log::warn!("equalizer update failed: {e}");
                }
                false
            },
        );
    }

    pub fn commit_equalizer(&mut self) {
        self.save_soon();
        self.send_equalizer_live();
    }

    /// Opens the Get Info sheet for `track`, immediately displaying everything Lyra already
    /// holds and enriching composer/ISRC/release metadata from the catalog if missing.
    pub fn open_track_info(&mut self, mut track: Track) {
        self.menu = None;
        self.playlist_menu = None;
        self.output_picker_open = false;
        self.quality_popover_open = false;
        self.eq_open = false;
        self.eq_numeric_draft = None;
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
    use lyra_core::{
        EqualizerMode, EqualizerPreset, ParamFilterKind, Playback, PlayerStatus, StreamQuality,
        Track,
    };

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    #[derive(Default)]
    struct EqSpyPlayback {
        inner: lyra_core::mock::MockPlayback,
        applied: Mutex<Vec<EqualizerSettings>>,
        /// One-shot gate that holds the first equalizer call between entry and completion.
        gate: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    }

    impl EqSpyPlayback {
        fn applied(&self) -> Vec<EqualizerSettings> {
            self.applied.lock().unwrap().clone()
        }
    }

    impl Playback for EqSpyPlayback {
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

        fn seek(&self, position_ms: u64) -> lyra_core::Result<()> {
            self.inner.seek(position_ms)
        }

        fn set_volume(&self, volume: u8) -> lyra_core::Result<()> {
            self.inner.set_volume(volume)
        }

        fn status(&self) -> lyra_core::Result<PlayerStatus> {
            self.inner.status()
        }

        fn prefetch(
            &self,
            upcoming: &[Track],
            pref: lyra_core::PlaybackPref,
        ) -> lyra_core::Result<()> {
            self.inner.prefetch(upcoming, pref)
        }

        fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
            self.inner.lossless_status()
        }

        fn drm_sign_in(
            &self,
            apple_id: &str,
            password: &str,
        ) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_sign_in(apple_id, password)
        }

        fn drm_submit_code(&self, code: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_submit_code(code)
        }

        fn drm_sign_out(&self) -> lyra_core::Result<()> {
            self.inner.drm_sign_out()
        }

        fn set_credentials(&self, creds: &lyra_core::Credentials) -> lyra_core::Result<()> {
            self.inner.set_credentials(creds)
        }

        fn set_equalizer(&self, eq: &EqualizerSettings) -> lyra_core::Result<()> {
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.recv();
            }
            self.applied.lock().unwrap().push(eq.clone());
            self.inner.set_equalizer(eq)
        }
    }

    fn equalizer_with_first_band(gain: f32) -> EqualizerSettings {
        let mut eq = EqualizerSettings {
            enabled: true,
            preset: EqualizerPreset::Custom,
            ..Default::default()
        };
        eq.bands[0] = gain;
        eq
    }

    #[test]
    fn delayed_equalizer_preview_workers_apply_only_the_latest_curve() {
        let spy = std::sync::Arc::new(EqSpyPlayback::default());
        let dispatch = EqDispatch::default();
        let earlier = equalizer_with_first_band(3.0);
        let later = equalizer_with_first_band(-4.0);

        // Two previews are sent while the drag continues. The newer worker runs first and the
        // delayed older worker wakes afterwards; it must fold onto the newest curve.
        dispatch.publish(earlier);
        dispatch.publish(later.clone());
        dispatch.apply_latest(&*spy).unwrap();
        dispatch.apply_latest(&*spy).unwrap();

        assert_eq!(spy.applied(), vec![later]);
    }

    #[test]
    fn delayed_equalizer_preview_does_not_overwrite_release_commit() {
        let spy = std::sync::Arc::new(EqSpyPlayback::default());
        let dispatch = EqDispatch::default();
        let preview = equalizer_with_first_band(2.0);
        let commit = equalizer_with_first_band(-6.0);

        // Releasing previews and commits one curve; the commit worker runs before the delayed
        // preview worker for the drag.
        dispatch.publish(preview);
        dispatch.publish(commit.clone());
        dispatch.apply_latest(&*spy).unwrap();
        dispatch.apply_latest(&*spy).unwrap();

        assert_eq!(spy.applied(), vec![commit]);
    }

    #[test]
    fn equalizer_dispatch_serializes_an_in_flight_preview_before_a_later_commit() {
        use std::sync::mpsc;

        let spy = std::sync::Arc::new(EqSpyPlayback::default());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *spy.gate.lock().unwrap() = Some((entered_tx, release_rx));

        let dispatch = std::sync::Arc::new(EqDispatch::default());
        let preview = equalizer_with_first_band(4.0);
        let commit = equalizer_with_first_band(-5.0);
        dispatch.publish(preview.clone());

        let old_dispatch = std::sync::Arc::clone(&dispatch);
        let old_spy = std::sync::Arc::clone(&spy);
        let old = std::thread::spawn(move || old_dispatch.apply_latest(&*old_spy));
        entered_rx
            .recv()
            .expect("preview worker reached the backend");

        dispatch.publish(commit.clone());
        let new_dispatch = std::sync::Arc::clone(&dispatch);
        let new_spy = std::sync::Arc::clone(&spy);
        let new = std::thread::spawn(move || new_dispatch.apply_latest(&*new_spy));

        // The old call still owns the apply lock across the backend call, so the newer worker
        // cannot write first and then be overwritten when the old call resumes.
        assert!(dispatch.applied.try_lock().is_err());
        release_tx.send(()).unwrap();
        old.join().unwrap().unwrap();
        new.join().unwrap().unwrap();

        assert_eq!(spy.applied(), vec![preview, commit]);
    }

    #[test]
    fn startup_restore_and_live_equalizer_updates_share_the_ordered_dispatch() {
        let spy = std::sync::Arc::new(EqSpyPlayback::default());
        let saved = Saved {
            equalizer: equalizer_with_first_band(5.0),
            ..Saved::default()
        };
        let mut s = Lyra::new(Backend::with_playback(spy.clone()), saved);
        // Publish the saved curve but leave its worker delayed.
        s.restore_audio_prefs();
        let delayed_restore = std::sync::Arc::clone(&s.eq_dispatch);
        assert!(spy.applied().is_empty());

        // A later release commit runs first.
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_band_preview(0, -2.0);
        s.commit_equalizer();
        let commit = s.equalizer.clone();
        assert_eq!(spy.applied(), vec![commit.clone()]);
        assert_eq!(
            delayed_restore
                .latest
                .lock()
                .unwrap()
                .latest
                .as_ref()
                .map(|(_, eq)| eq),
            Some(&commit),
            "the live commit replaced the startup curve in the shared dispatch"
        );

        // When the delayed startup worker finally wakes, it sees the commit already applied.
        delayed_restore.apply_latest(&*spy).unwrap();
        assert_eq!(spy.applied(), vec![commit]);
    }

    #[test]
    fn app_equalizer_preview_and_release_commit_use_latest_wins_dispatch() {
        let spy = std::sync::Arc::new(EqSpyPlayback::default());
        let mut s = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(s.add_equalizer_filter());
        s.preview_parametric_point(0, 120.0, 2.0);
        s.preview_parametric_point(0, 260.0, -4.5);
        s.commit_equalizer_filter();
        let commit = s.equalizer.clone();
        assert_eq!(
            s.eq_dispatch
                .latest
                .lock()
                .unwrap()
                .latest
                .as_ref()
                .map(|(_, eq)| eq),
            Some(&commit)
        );

        // A delayed older preview worker shares the same dispatch and cannot undo the commit.
        s.eq_dispatch.apply_latest(&*spy).unwrap();
        assert_eq!(spy.applied().last(), Some(&commit));
    }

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

    #[test]
    fn named_equalizer_presets_save_load_delete_and_keep_graphic_bands() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(s.add_equalizer_filter());
        s.set_equalizer_filter_kind(0, ParamFilterKind::LowShelf);
        s.preview_parametric_point(0, 105.0, 5.5);
        s.set_equalizer_filter_q_preview(0, 0.7);
        s.commit_equalizer_filter();
        s.set_equalizer_preamp_preview(-4.5);
        s.commit_equalizer();

        s.eq_preset_name = "  Headphones  ".into();
        assert!(s.save_named_eq_preset());
        assert_eq!(s.eq_preset_name, "Headphones");
        assert_eq!(s.eq_named_presets.len(), 1);
        let preset = &s.eq_named_presets[0];
        assert_eq!(preset.name, "Headphones");
        assert!(!preset.auto_preamp);
        assert_eq!(preset.preamp, -4.5);
        assert_eq!(preset.parametric.len(), 1);
        assert_eq!(preset.parametric.get(0).unwrap().frequency, 105.0);
        assert_eq!(preset.parametric.get(0).unwrap().gain, 5.5);

        // Shape the graphic curve; named parametric presets must never alter it.
        s.set_equalizer_mode(EqualizerMode::Graphic);
        s.select_equalizer_preset(EqualizerPreset::Jazz);
        s.set_equalizer_band_preview(2, 6.0);
        let graphic_bands = s.equalizer.bands;
        let graphic_preset = s.equalizer.preset;
        assert_eq!(graphic_preset, EqualizerPreset::Custom);

        // Same trimmed/case-insensitive name replaces in place instead of duplicating.
        s.set_equalizer_mode(EqualizerMode::Parametric);
        s.set_equalizer_filter_gain_preview(0, -3.0);
        s.set_equalizer_filter_frequency_preview(0, 200.0);
        s.commit_equalizer_filter();
        s.set_equalizer_auto_preamp(true);
        s.eq_preset_name = "headphones".into();
        assert!(s.save_named_eq_preset());
        assert_eq!(s.eq_named_presets.len(), 1);
        let preset = &s.eq_named_presets[0];
        assert_eq!(preset.name, "headphones");
        assert!(preset.auto_preamp);
        assert_eq!(preset.preamp, -4.5);
        assert_eq!(preset.parametric.get(0).unwrap().frequency, 200.0);
        assert_eq!(preset.parametric.get(0).unwrap().gain, -3.0);
        assert_eq!(s.equalizer.bands, graphic_bands);
        assert_eq!(s.equalizer.preset, graphic_preset);

        // Blank names are rejected.
        s.eq_preset_name = " \t ".into();
        assert!(!s.save_named_eq_preset());
        assert_eq!(s.eq_named_presets.len(), 1);

        // Save a second preset with a manual preamp.
        s.set_equalizer_auto_preamp(false);
        s.set_equalizer_preamp_preview(-2.5);
        s.commit_equalizer();
        s.eq_preset_name = " Manual ".into();
        assert!(s.save_named_eq_preset());
        assert_eq!(s.eq_named_presets.len(), 2);
        assert_eq!(s.eq_named_presets[1].name, "Manual");
        assert!(!s.eq_named_presets[1].auto_preamp);
        assert_eq!(s.eq_named_presets[1].preamp, -2.5);

        // Load restores curve + preamp/auto mode while keeping graphic bands intact.
        s.set_equalizer_mode(EqualizerMode::Graphic);
        s.select_equalizer_preset(EqualizerPreset::Rock);
        s.set_equalizer_band_preview(0, 10.0);
        let graphic_bands = s.equalizer.bands;
        let graphic_preset = s.equalizer.preset;
        s.equalizer.parametric = lyra_core::ParamEq::default();
        s.equalizer.enabled = false;
        s.equalizer.auto_preamp = false;
        s.equalizer.preamp = 0.0;

        s.load_named_eq_preset(0);
        assert_eq!(s.equalizer.mode, EqualizerMode::Parametric);
        assert!(s.equalizer.enabled);
        assert!(s.equalizer.auto_preamp);
        assert_eq!(s.equalizer.preamp, -4.5);
        assert_eq!(s.equalizer.parametric.len(), 1);
        assert_eq!(s.equalizer.parametric.get(0).unwrap().frequency, 200.0);
        assert_eq!(s.equalizer.parametric.get(0).unwrap().gain, -3.0);
        assert_eq!(s.equalizer.bands, graphic_bands);
        assert_eq!(s.equalizer.preset, graphic_preset);
        assert!(!s.eq_preset_menu_open);
        assert!(s.eq_profile_notice.is_none());

        s.load_named_eq_preset(1);
        assert!(!s.equalizer.auto_preamp);
        assert_eq!(s.equalizer.preamp, -2.5);
        assert_eq!(s.equalizer.bands, graphic_bands);
        assert_eq!(s.equalizer.preset, graphic_preset);

        // Out of range operations do nothing.
        s.load_named_eq_preset(99);
        assert_eq!(s.equalizer.parametric.get(0).unwrap().frequency, 200.0);
        s.delete_named_eq_preset(99);
        assert_eq!(s.eq_named_presets.len(), 2);

        // The list is bounded; saving beyond the limit fails without changing the list.
        s.eq_named_presets.clear();
        for index in 0..EQ_NAMED_PRESET_MAX {
            s.eq_preset_name = format!("Preset {index}");
            assert!(s.save_named_eq_preset());
        }
        assert_eq!(s.eq_named_presets.len(), EQ_NAMED_PRESET_MAX);
        s.eq_preset_name = "One too many".into();
        assert!(!s.save_named_eq_preset());
        assert_eq!(s.eq_named_presets.len(), EQ_NAMED_PRESET_MAX);

        // Names are trimmed and bounded.
        s.delete_named_eq_preset(0);
        assert_eq!(s.eq_named_presets.len(), EQ_NAMED_PRESET_MAX - 1);
        s.eq_preset_name = format!("  {}  ", "n".repeat(EQ_NAMED_PRESET_NAME_MAX + 20));
        assert!(s.save_named_eq_preset());
        assert_eq!(s.eq_preset_name.chars().count(), EQ_NAMED_PRESET_NAME_MAX);
        assert_eq!(
            s.eq_named_presets.last().unwrap().name,
            "n".repeat(EQ_NAMED_PRESET_NAME_MAX)
        );

        // Delete removes the requested preset and ignores stale indices.
        let before = s.eq_named_presets.len();
        s.delete_named_eq_preset(1);
        assert_eq!(s.eq_named_presets.len(), before - 1);
        s.delete_named_eq_preset(before);
        assert_eq!(s.eq_named_presets.len(), before - 1);
    }

    #[test]
    fn preview_parametric_point_updates_frequency_and_gain_with_live_audio() {
        let mock_pb = std::sync::Arc::new(lyra_core::mock::MockPlayback::default());
        let mut s = Lyra::new(Backend::with_playback(mock_pb), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(s.add_equalizer_filter());
        s.set_equalizer_filter_q_preview(0, 2.0);
        s.commit_equalizer_filter();

        s.sync = false;
        s.prefs_save_at = None;
        s.defer_spawns = true;
        let spawned_before = s.deferred_spawns.len();
        s.preview_parametric_point(0, 250.0, -7.5);
        let filter = *s.equalizer.parametric.get(0).unwrap();
        assert_eq!(filter.frequency, 250.0);
        assert_eq!(filter.gain, -7.5);
        assert_eq!(s.equalizer.mode, EqualizerMode::Parametric);
        assert!(s.equalizer.enabled);
        assert_eq!(s.eq_param_selected, 0);
        assert_eq!(
            s.deferred_spawns.len(),
            spawned_before + 1,
            "live audio updates during the drag"
        );
        assert!(
            s.prefs_save_at.is_none(),
            "preview does not schedule a save"
        );
        s.defer_spawns = false;
        s.deferred_spawns.clear();

        // Out of range index and non-finite values stay bounded without panicking.
        s.preview_parametric_point(99, 100.0, 1.0);
        s.preview_parametric_point(0, f32::NAN, f32::INFINITY);
        let filter = *s.equalizer.parametric.get(0).unwrap();
        assert_eq!(filter.frequency, 1_000.0);
        assert_eq!(filter.gain, 0.0);
        assert!(s.prefs_save_at.is_none());

        // Releasing commits through the existing commit method.
        s.preview_parametric_point(0, 300.0, 2.0);
        assert!(s.prefs_save_at.is_none());
        s.commit_equalizer_filter();
        let filter = *s.equalizer.parametric.get(0).unwrap();
        assert_eq!(filter.frequency, 300.0);
        assert_eq!(filter.gain, 2.0);
        assert!(s.prefs_save_at.is_some());
    }

    #[test]
    fn export_profile_uses_effective_preamp_and_active_sample_rate() {
        let mock_pb = std::sync::Arc::new(lyra_core::mock::MockPlayback::default());
        let mut s = Lyra::new(Backend::with_playback(mock_pb), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(s.add_equalizer_filter());
        s.preview_parametric_point(0, 1_000.0, 6.0);
        s.commit_equalizer_filter();
        s.set_equalizer_preamp_preview(-4.5);
        s.commit_equalizer();

        assert_eq!(s.active_sample_rate(), None);
        let exported = s.export_equalizer_profile();
        assert!(exported.starts_with("Preamp: -4.5 dB\n"), "{exported}");
        let parsed = EqProfile::parse(&exported).expect("exported profile");
        assert_eq!(parsed.preamp_db, -4.5);
        assert_eq!(parsed.filters.len(), 1);
        assert_eq!(parsed.filters.get(0).unwrap().frequency, 1_000.0);
        assert_eq!(parsed.filters.get(0).unwrap().gain, 6.0);

        // Automatic preamp follows the rendered output rate, not the source metadata rate when
        // a mixed-rate transition keeps incoming playback at the active output rate.
        s.set_equalizer_auto_preamp(true);
        s.status.state = lyra_core::PlayerState::Playing;
        s.quality = Some(lyra_core::StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(48_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        });
        let source_quality = lyra_core::StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(32_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        };
        s.status.quality = Some(source_quality.clone());
        s.status.render_sample_rate = Some(192_000);
        s.equalizer.mode = EqualizerMode::Graphic;
        s.equalizer.bands = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, -12.0];
        assert_eq!(s.active_sample_rate(), Some(192_000));
        assert_eq!(s.status.quality, Some(source_quality));
        assert_eq!(
            s.status.quality.as_ref().unwrap().label(),
            "24-bit/32 kHz ALAC",
            "source quality metadata and label stay intact"
        );
        let effective = s.equalizer.preamp_db_for_rate(192_000);
        assert_ne!(
            effective,
            s.equalizer.preamp_db_for_rate(32_000),
            "the render rate changes automatic preamp headroom"
        );
        assert_eq!(s.equalizer_preamp_db(), effective);
        let exported = s.export_equalizer_profile();
        assert!(
            exported.starts_with(&format!("Preamp: {:.1} dB", effective)),
            "{exported}"
        );
        let parsed = EqProfile::parse(&exported).expect("exported profile");
        assert!((parsed.preamp_db - effective).abs() < 0.06);

        // Missing or zero render rate falls back to live source quality, then the selected one.
        s.status.render_sample_rate = Some(0);
        assert_eq!(s.active_sample_rate(), Some(32_000));
        s.status.render_sample_rate = None;
        assert_eq!(s.active_sample_rate(), Some(32_000));
        s.status.quality = None;
        assert_eq!(s.active_sample_rate(), Some(48_000));

        // No active playback state means no active rate even with render rate and quality.
        s.status.render_sample_rate = Some(192_000);
        s.status.state = lyra_core::PlayerState::Idle;
        assert_eq!(s.active_sample_rate(), None);
        assert_eq!(s.equalizer_preamp_db(), s.equalizer.preamp_db());

        // Paused still counts as an active stream.
        s.status.state = lyra_core::PlayerState::Paused;
        assert_eq!(s.active_sample_rate(), Some(192_000));
    }

    #[test]
    fn stacked_boost_headroom_survives_apo_round_trip_takeover_and_named_presets() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        for _ in 0..3 {
            assert!(s.add_equalizer_filter());
        }
        for index in 0..3 {
            s.set_equalizer_filter_kind(index, ParamFilterKind::Peak);
            s.set_equalizer_filter_frequency_preview(index, 1_000.0);
            s.set_equalizer_filter_gain_preview(index, 24.0);
            s.set_equalizer_filter_q_preview(index, 1.0);
        }
        s.commit_equalizer_filter();
        s.set_equalizer_auto_preamp(true);
        let automatic = s.equalizer_preamp_db();
        assert!(
            automatic < EQ_PREAMP_MIN_DB,
            "stacked boosts need stronger attenuation than the manual minimum: {automatic}"
        );

        let exported = s.export_equalizer_profile();
        let parsed = EqProfile::parse(&exported).expect("round trip");
        assert!(
            (parsed.preamp_db - automatic).abs() < 0.051,
            "APO round trip lost headroom: {automatic} -> {} ({exported})",
            parsed.preamp_db
        );
        s.paste_equalizer_profile(&exported);
        assert!(!s.equalizer.auto_preamp);
        assert_eq!(s.equalizer.preamp, parsed.preamp_db);
        assert_eq!(s.equalizer.mode, EqualizerMode::Parametric);

        s.set_equalizer_auto_preamp(true);
        let automatic = s.equalizer_preamp_db();
        s.set_equalizer_auto_preamp(false);
        assert_eq!(s.equalizer.preamp, automatic);
        s.set_equalizer_preamp_preview(automatic + 0.5);
        assert!(
            s.equalizer.preamp > automatic && s.equalizer.preamp < EQ_PREAMP_MIN_DB,
            "trimming an inherited strong preamp jumped to {} from {automatic}",
            s.equalizer.preamp
        );

        s.eq_preset_name = "Stacked".into();
        assert!(s.save_named_eq_preset());
        let stored = s.equalizer.preamp;
        assert_eq!(s.eq_named_presets[0].preamp, stored);
        let saved = Saved {
            equalizer: s.equalizer.clone(),
            eq_named_presets: s.eq_named_presets.clone(),
            ..Saved::default()
        };
        let json = serde_json::to_string(&saved).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.equalizer.preamp, stored);
        assert_eq!(back.eq_named_presets[0].preamp, stored);
    }

    #[test]
    fn numeric_draft_clears_when_filters_are_replaced_or_closed() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.open_equalizer();
        s.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(s.add_equalizer_filter());
        let draft = || EqNumericDraft {
            index: 0,
            field: EqNumericField::Gain,
            text: "-3.5".into(),
            original: 0.0,
        };

        s.eq_numeric_draft = Some(draft());
        s.close_equalizer();
        assert!(s.eq_numeric_draft.is_none());

        s.open_equalizer();
        s.eq_numeric_draft = Some(draft());
        s.reset_equalizer();
        assert!(s.eq_numeric_draft.is_none());

        assert!(s.add_equalizer_filter());
        s.eq_numeric_draft = Some(draft());
        s.apply_equalizer_profile(EqProfile {
            preamp_db: 0.0,
            filters: ParamEq::default(),
            skipped: 0,
        });
        assert!(s.eq_numeric_draft.is_none());

        assert!(s.add_equalizer_filter());
        s.eq_preset_name = "  Desk Bass  ".into();
        assert!(s.save_named_eq_preset());
        assert_eq!(s.eq_preset_name, "Desk Bass");
        assert_eq!(s.eq_preset_name_input.text, "Desk Bass");
        s.eq_numeric_draft = Some(draft());
        s.load_named_eq_preset(0);
        assert!(s.eq_numeric_draft.is_none());

        s.eq_numeric_draft = Some(draft());
        assert!(s.remove_equalizer_filter(0));
        assert!(s.eq_numeric_draft.is_none());

        assert!(s.add_equalizer_filter());
        s.eq_numeric_draft = Some(draft());
        s.set_equalizer_filter_kind(0, ParamFilterKind::HighPass);
        assert!(s.eq_numeric_draft.is_none());

        s.eq_numeric_draft = Some(draft());
        s.set_equalizer_mode(EqualizerMode::Graphic);
        assert!(s.eq_numeric_draft.is_none());

        s.eq_numeric_draft = Some(draft());
        assert!(s.add_equalizer_filter());
        assert!(s.eq_numeric_draft.is_none());
    }
}
