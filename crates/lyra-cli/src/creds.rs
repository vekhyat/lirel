//! Read-only loader for Lyra's saved Apple Music credentials and playback preferences.
//!
//! Checks both the OS store (`org.freedesktop.secrets` over blocking `zbus` on Linux, Credential
//! Manager on Windows) and the fallback config file (`~/.config/lyra/credentials.json`), selecting the newest
//! generation just like `lyra-app`. Never panics or fails when credentials or D-Bus are absent.
#![cfg_attr(not(feature = "real"), allow(dead_code))]

use std::path::{Path, PathBuf};

use lyra_core::{
    Credentials, EqualizerSettings, LoudnessSettings, Playback, PlaybackPref, QualityPref,
    SingAlongSettings, SpatialMode, TransitionMode,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;

#[cfg(any(target_os = "linux", windows))]
const SECRET_SERVICE_NAME: &str = "dev.lyra.apple-music";

#[derive(Clone, Debug, Deserialize)]
struct StoredSession {
    #[serde(flatten)]
    creds: Credentials,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    forgotten: bool,
}

#[derive(Deserialize)]
struct PrefsEnvelope<T> {
    lyra: Option<T>,
}

/// What Settings says about the sound, for the player to follow.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SoundSettings {
    output_device: Option<String>,
    equalizer: EqualizerSettings,
    transition_mode: TransitionMode,
    loudness_norm: LoudnessSettings,
    sing_along: SingAlongSettings,
}

impl SoundSettings {
    pub fn apply(&self, playback: &dyn Playback) {
        let _ = playback.set_transition_mode(self.transition_mode);
        let _ = playback.set_loudness_norm(self.loudness_norm);
        let _ = playback.set_sing_along(self.sing_along);
        if let Some(id) = &self.output_device {
            let _ = playback.set_output_device(id);
        }
        if self.equalizer.enabled {
            let _ = playback.set_equalizer(&self.equalizer);
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct SavedAudioPrefs {
    volume: f32,
    quality: QualityPref,
    dolby_atmos: bool,
    atmos_spatial_only: bool,
    spatial_audio: SpatialMode,
    apple_binaural: bool,
}

impl Default for SavedAudioPrefs {
    fn default() -> Self {
        Self {
            volume: 0.8,
            quality: QualityPref::HiResLossless,
            dolby_atmos: false,
            atmos_spatial_only: false,
            spatial_audio: SpatialMode::Auto,
            apple_binaural: false,
        }
    }
}

/// Playback defaults read from `~/.config/lyra/prefs.json` (or sensible fallbacks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioDefaults {
    pub volume_pct: u8,
    pub pref: PlaybackPref,
}

impl Default for AudioDefaults {
    fn default() -> Self {
        Self {
            volume_pct: 80,
            pref: PlaybackPref::from(QualityPref::HiResLossless),
        }
    }
}

fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("lyra"))
}

fn decode_session(bytes: &[u8]) -> Option<StoredSession> {
    serde_json::from_slice(bytes).ok()
}

fn read_fallback_file(dir: &Path) -> Option<StoredSession> {
    let bytes = std::fs::read(dir.join("credentials.json")).ok()?;
    decode_session(&bytes)
}

fn pick_newest_session(
    from_vault: Option<StoredSession>,
    from_file: Option<StoredSession>,
) -> Option<Credentials> {
    let winner = match (from_vault, from_file) {
        (Some(v), Some(f)) => {
            if f.generation > v.generation {
                f
            } else {
                v
            }
        }
        (Some(s), None) | (None, Some(s)) => s,
        (None, None) => return None,
    };
    if winner.forgotten || !winner.creds.signed_in() {
        None
    } else {
        Some(winner.creds)
    }
}

/// Reads saved credentials from the OS store and/or `~/.config/lyra/credentials.json`.
/// Returns `None` cleanly if signed out, unavailable, or unreadable.
pub fn load_credentials() -> Option<Credentials> {
    let from_vault = read_secret_service().and_then(|bytes| decode_session(&bytes));
    let from_file = config_dir().as_deref().and_then(read_fallback_file);
    pick_newest_session(from_vault, from_file)
}

/// Reads saved playback quality & volume defaults from `~/.config/lyra/prefs.json`.
pub fn load_audio_defaults() -> AudioDefaults {
    let Some(dir) = config_dir() else {
        return AudioDefaults::default();
    };
    load_audio_defaults_from(&dir)
}

/// Reads the saved sound settings from `~/.config/lyra/prefs.json`.
pub fn load_sound_settings() -> SoundSettings {
    config_dir()
        .and_then(|dir| read_prefs(&dir))
        .unwrap_or_default()
}

fn read_prefs<T: DeserializeOwned>(dir: &Path) -> Option<T> {
    let bytes = std::fs::read(dir.join("prefs.json")).ok()?;
    serde_json::from_slice::<PrefsEnvelope<T>>(&bytes)
        .ok()?
        .lyra
}

fn load_audio_defaults_from(dir: &Path) -> AudioDefaults {
    let Some(saved) = read_prefs::<SavedAudioPrefs>(dir) else {
        return AudioDefaults::default();
    };
    let volume_pct = if saved.volume.is_finite() {
        (saved.volume.clamp(0.0, 1.0) * 100.0).round() as u8
    } else {
        80
    };
    AudioDefaults {
        volume_pct,
        pref: PlaybackPref {
            spatial_only: saved.atmos_spatial_only,
            apple_binaural: saved.apple_binaural,
            ..PlaybackPref::with_spatial(saved.quality, saved.dolby_atmos, saved.spatial_audio)
        },
    }
}

#[cfg(target_os = "linux")]
fn read_secret_service() -> Option<Vec<u8>> {
    use std::collections::HashMap;
    use zbus::{Connection, Proxy, block_on};
    use zbus::{OwnedObjectPath, OwnedVariant, Variant};

    block_on(async {
        let conn = Connection::session().await.ok()?;
        let service = Proxy::new(
            &conn,
            "org.freedesktop.secrets",
            "/org/freedesktop/secrets",
            "org.freedesktop.Secret.Service",
        )
        .await
        .ok()?;

        let (_output, session_path): (OwnedVariant, OwnedObjectPath) = service
            .call("OpenSession", &("plain", Variant::from("")))
            .await
            .ok()?;

        let mut attrs: HashMap<&str, &str> = HashMap::with_capacity(1);
        attrs.insert("service", SECRET_SERVICE_NAME);

        let result = async {
            let (unlocked, _locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
                service.call("SearchItems", &(&attrs,)).await.ok()?;
            if unlocked.is_empty() {
                return None;
            }
            type RawSecret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
            let secrets: HashMap<OwnedObjectPath, RawSecret> = service
                .call("GetSecrets", &(&unlocked, &session_path))
                .await
                .ok()?;
            // Pick the newest valid StoredSession among matching unlocked items.
            secrets
                .into_values()
                .filter_map(|(_sess, _params, value, _content_type)| {
                    let generation = decode_session(&value)?.generation;
                    Some((generation, value))
                })
                .max_by_key(|(generation, _)| *generation)
                .map(|(_, value)| value)
        }
        .await;

        if let Ok(sess_proxy) = Proxy::new(
            &conn,
            "org.freedesktop.secrets",
            session_path.as_str(),
            "org.freedesktop.Secret.Session",
        )
        .await
        {
            let _ = sess_proxy.call_noreply("Close", &()).await;
        }
        result
    })
}

/// The window keeps the session as one generic credential named after the service.
#[cfg(windows)]
fn read_secret_service() -> Option<Vec<u8>> {
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };

    let name: Vec<u16> = SECRET_SERVICE_NAME.encode_utf16().chain([0]).collect();
    let mut found: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `name` ends with a zero and outlives the call, and `found` is a valid place for the
    // pointer that Windows writes on success.
    if unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
        return None;
    }
    // SAFETY: the call succeeded, so `found` points to a credential that stays valid until
    // `CredFree`, and its blob has the given size. An empty blob can have a null pointer.
    unsafe {
        let credential = &*found;
        let secret = (!credential.CredentialBlob.is_null()).then(|| {
            let len = credential.CredentialBlobSize as usize;
            std::slice::from_raw_parts(credential.CredentialBlob, len).to_vec()
        });
        CredFree(found.cast());
        secret
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn read_secret_service() -> Option<Vec<u8>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(token: &str, generation: u64, forgotten: bool) -> StoredSession {
        StoredSession {
            creds: Credentials {
                developer_token: "dev-jwt".into(),
                media_user_token: token.into(),
                storefront: "us".into(),
            },
            generation,
            forgotten,
        }
    }

    #[test]
    fn newer_generation_wins_and_tombstone_suppresses_login() {
        let old = sample_session("old-tok", 10, false);
        let newer = sample_session("new-tok", 20, false);
        let picked = pick_newest_session(Some(old.clone()), Some(newer)).unwrap();
        assert_eq!(picked.media_user_token, "new-tok");

        let tombstone = sample_session("", 30, true);
        assert!(pick_newest_session(Some(old), Some(tombstone)).is_none());
    }

    #[test]
    fn decodes_both_versioned_and_legacy_credentials_json() {
        let legacy = br#"{"developer_token":"dev","media_user_token":"mut","storefront":"gb"}"#;
        let parsed = decode_session(legacy).expect("legacy credentials json");
        assert_eq!(parsed.creds.storefront, "gb");
        assert_eq!(parsed.generation, 0);
        assert!(!parsed.forgotten);

        let versioned = br#"{"developer_token":"dev","media_user_token":"mut","storefront":"us","generation":42,"forgotten":false}"#;
        let parsed2 = decode_session(versioned).expect("versioned credentials json");
        assert_eq!(parsed2.generation, 42);
    }

    #[test]
    fn the_sound_settings_of_the_window_are_read() {
        let json = r#"{"lyra":{"output_device":"dac","transition_mode":"AutoMix",
            "equalizer":{"enabled":true},"page":"Home"}}"#;
        let dir = std::env::temp_dir().join(format!("lyra-cli-sound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("prefs.json"), json).unwrap();
        let sound: Option<SoundSettings> = read_prefs(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        let sound = sound.unwrap();
        assert_eq!(sound.output_device.as_deref(), Some("dac"));
        assert_eq!(sound.transition_mode, TransitionMode::AutoMix);
        assert!(sound.equalizer.enabled);
    }

    #[test]
    fn audio_defaults_fall_back_cleanly_when_missing() {
        let missing = Path::new("/nonexistent/lyra-cli-prefs-test-dir");
        assert_eq!(load_audio_defaults_from(missing), AudioDefaults::default());
    }
}
