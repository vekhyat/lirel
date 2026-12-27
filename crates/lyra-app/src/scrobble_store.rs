//! Secure storage for Last.fm scrobbling credentials.
//!
//! Prefers the OS credential store (Secret Service D-Bus keyring on Linux) via Rune under a
//! dedicated `lyra-lastfm` service name. When the OS keyring is unavailable, falls back to an
//! owner-only `~/.config/lyra/lastfm.json` file (`0700` directory, `0600` file) written
//! atomically via a temporary file + rename.
//!
//! Every function here may block on D-Bus or disk I/O; callers run them on background workers.
//! `api_secret` and `session_key` are redacted in `Debug` and are never written to logs.

use std::path::{Path, PathBuf};

use lyra_scrobble::{AuthSession, ScrobbleConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SERVICE: &str = "lyra-lastfm";
const ACCOUNT: &str = "lastfm-session";
const FALLBACK_FILE: &str = "lastfm.json";

/// Persisted Last.fm credentials for scrobbling.
///
/// `Debug` redacts `api_secret` and `session_key` (and `api_key`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastFmCredentials {
    // Older records always contain the user's pair. Never replace it with the build's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    built_in_key_id: Option<[u8; 32]>,
    pub session_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

impl LastFmCredentials {
    pub fn new(cfg: &ScrobbleConfig, session: AuthSession, built_in: bool) -> Self {
        let mut creds = Self {
            session_key: session.key,
            username: session.username,
            ..Self::default()
        };
        if built_in {
            creds.built_in_key_id = Some(Sha256::digest(&cfg.api_key).into());
        } else {
            creds.api_key.clone_from(&cfg.api_key);
            creds.api_secret.clone_from(&cfg.api_secret);
        }
        creds
    }

    pub fn is_built_in(&self) -> bool {
        self.built_in_key_id.is_some()
    }

    fn is_complete(&self) -> bool {
        !self.session_key.trim().is_empty()
            && if self.is_built_in() {
                self.api_key.is_empty() && self.api_secret.is_empty()
            } else {
                !self.api_key.trim().is_empty() && !self.api_secret.trim().is_empty()
            }
    }

    /// A session belongs to one API key. A build with another key cannot use it.
    pub fn config(&self, built_in: Option<&ScrobbleConfig>) -> Option<ScrobbleConfig> {
        if let Some(id) = self.built_in_key_id {
            let cfg = built_in?;
            let current: [u8; 32] = Sha256::digest(&cfg.api_key).into();
            return (id == current).then(|| cfg.clone());
        }
        Some(ScrobbleConfig {
            api_key: self.api_key.clone(),
            api_secret: self.api_secret.clone(),
        })
    }
}

impl std::fmt::Debug for LastFmCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LastFmCredentials")
            .field("api_key", &redact(&self.api_key))
            .field("api_secret", &"<redacted>")
            .field("session_key", &"<redacted>")
            .field("username", &self.username)
            .finish()
    }
}

fn redact(value: &str) -> &'static str {
    if value.is_empty() {
        "<empty>"
    } else {
        "<redacted>"
    }
}

trait Vault {
    fn write(&self, bytes: &[u8]) -> Result<(), String>;
    fn read(&self) -> Result<Option<Vec<u8>>, String>;
    fn delete(&self) -> Result<(), String>;
}

struct SystemVault;

impl Vault for SystemVault {
    fn write(&self, bytes: &[u8]) -> Result<(), String> {
        rune::credentials::Credentials::system()
            .write(SERVICE, ACCOUNT, bytes)
            .map_err(|e| e.to_string())
    }

    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        match rune::credentials::Credentials::system().read(SERVICE) {
            Ok(Some(stored)) => Ok(Some(stored.secret().to_vec())),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn delete(&self) -> Result<(), String> {
        rune::credentials::Credentials::system()
            .delete(SERVICE)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[derive(Serialize, Deserialize)]
struct StoredCredentials {
    #[serde(flatten)]
    creds: LastFmCredentials,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    forgotten: bool,
}

fn encode(creds: &LastFmCredentials, generation: u64, forgotten: bool) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&StoredCredentials {
        creds: creds.clone(),
        generation,
        forgotten,
    })
    .map_err(|e| format!("couldn't encode Last.fm credentials: {e}"))
}

fn decode(bytes: &[u8]) -> Option<StoredCredentials> {
    serde_json::from_slice(bytes).ok()
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn next_generation(existing: u64) -> u64 {
    let now = unix_millis();
    if now > existing {
        now
    } else {
        existing.saturating_add(1)
    }
}

fn read_stored(vault: &impl Vault) -> Option<StoredCredentials> {
    vault.read().ok().flatten().and_then(|bytes| decode(&bytes))
}

fn current_generation(vault: &impl Vault, config: Option<&Path>) -> u64 {
    let from_vault = read_stored(vault).map(|s| s.generation).unwrap_or(0);
    let from_file = config
        .and_then(read_fallback)
        .map(|s| s.generation)
        .unwrap_or(0);
    from_vault.max(from_file)
}

/// Loads saved Last.fm credentials from the OS keyring or private fallback file.
pub fn load() -> Option<LastFmCredentials> {
    load_in(&SystemVault, fallback_dir().as_deref(), rune::is_headless())
}

fn load_in(vault: &impl Vault, config: Option<&Path>, headless: bool) -> Option<LastFmCredentials> {
    if headless {
        return None;
    }
    let from_vault = read_stored(vault);
    let from_file = config.and_then(read_fallback);
    let winner = match (from_vault, from_file) {
        (Some(vault_session), Some(file_session)) => {
            if file_session.generation > vault_session.generation {
                file_session
            } else {
                vault_session
            }
        }
        (Some(session), None) | (None, Some(session)) => session,
        (None, None) => return None,
    };
    if winner.forgotten || !winner.creds.is_complete() {
        None
    } else {
        Some(winner.creds)
    }
}

/// Saves Last.fm credentials to the OS keyring, falling back to `~/.config/lyra/lastfm.json`.
pub fn save(creds: &LastFmCredentials) -> Result<(), String> {
    save_in(
        &SystemVault,
        fallback_dir().as_deref(),
        rune::is_headless(),
        creds,
    )
}

fn save_in(
    vault: &impl Vault,
    config: Option<&Path>,
    headless: bool,
    creds: &LastFmCredentials,
) -> Result<(), String> {
    if !creds.is_complete() {
        return Err("Last.fm credentials are incomplete".into());
    }
    if headless {
        return Ok(());
    }
    let generation = next_generation(current_generation(vault, config));
    let json = encode(creds, generation, false)?;
    match vault.write(&json) {
        Ok(()) => {
            remove_fallback(config);
            Ok(())
        }
        Err(e) => {
            log::warn!(
                "OS credential store unavailable for Last.fm ({e}); falling back to config file"
            );
            write_fallback(config, &json)
        }
    }
}

/// Removes saved Last.fm credentials from the OS keyring and fallback file.
pub fn clear() {
    clear_in(&SystemVault, fallback_dir().as_deref(), rune::is_headless());
}

fn clear_in(vault: &impl Vault, config: Option<&Path>, headless: bool) {
    if headless {
        return;
    }
    let generation = next_generation(current_generation(vault, config));
    match vault.delete() {
        Ok(()) => remove_fallback(config),
        Err(e) => {
            log::warn!(
                "OS credential store unavailable for Last.fm ({e}); recording disconnect locally"
            );
            if let Ok(json) = encode(&LastFmCredentials::default(), generation, true)
                && let Err(write_err) = write_fallback(config, &json)
            {
                log::warn!("{write_err}");
            }
        }
    }
}

fn fallback_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("lyra"))
}

fn fallback_path(dir: &Path) -> PathBuf {
    dir.join(FALLBACK_FILE)
}

fn read_fallback(dir: &Path) -> Option<StoredCredentials> {
    let bytes = std::fs::read(fallback_path(dir)).ok()?;
    decode(&bytes)
}

fn write_fallback(dir: Option<&Path>, json: &[u8]) -> Result<(), String> {
    let Some(dir) = dir else {
        return Err("couldn't determine config directory for Last.fm credentials".into());
    };
    lyra_core::files::write_private(&fallback_path(dir), json)
        .map_err(|e| format!("couldn't save Last.fm credentials: {e}"))
}

fn remove_fallback(dir: Option<&Path>) {
    if let Some(dir) = dir {
        let _ = std::fs::remove_file(fallback_path(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_creds(session: &str) -> LastFmCredentials {
        LastFmCredentials {
            built_in_key_id: None,
            api_key: "key-12345".into(),
            api_secret: "super-secret-lastfm-value".into(),
            session_key: session.into(),
            username: Some("rj".into()),
        }
    }

    struct MemVault {
        inner: std::sync::Mutex<MemState>,
    }

    #[derive(Default)]
    struct MemState {
        secret: Option<Vec<u8>>,
        fail_write: bool,
        fail_read: bool,
        fail_delete: bool,
    }

    impl MemVault {
        fn ok(secret: Option<Vec<u8>>) -> Self {
            Self {
                inner: std::sync::Mutex::new(MemState {
                    secret,
                    ..Default::default()
                }),
            }
        }

        fn unavailable() -> Self {
            Self {
                inner: std::sync::Mutex::new(MemState {
                    secret: None,
                    fail_write: true,
                    fail_read: true,
                    fail_delete: true,
                }),
            }
        }
    }

    impl Vault for MemVault {
        fn write(&self, bytes: &[u8]) -> Result<(), String> {
            let mut state = self.inner.lock().expect("vault");
            if state.fail_write {
                return Err("secret service unavailable".into());
            }
            state.secret = Some(bytes.to_vec());
            Ok(())
        }

        fn read(&self) -> Result<Option<Vec<u8>>, String> {
            let state = self.inner.lock().expect("vault");
            if state.fail_read {
                return Err("secret service unavailable".into());
            }
            Ok(state.secret.clone())
        }

        fn delete(&self) -> Result<(), String> {
            let mut state = self.inner.lock().expect("vault");
            if state.fail_delete {
                return Err("secret service unavailable".into());
            }
            state.secret = None;
            Ok(())
        }
    }

    #[test]
    fn debug_redacts_secret_and_session_key() {
        let creds = sample_creds("sk-top-secret-999");
        let shown = format!("{creds:?}");
        assert!(!shown.contains("super-secret-lastfm-value"), "{shown}");
        assert!(!shown.contains("sk-top-secret-999"), "{shown}");
        assert!(!shown.contains("key-12345"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(shown.contains("rj"), "{shown}");
    }

    #[test]
    fn built_in_session_stores_neither_value_and_requires_the_original_key() {
        let cfg = ScrobbleConfig {
            api_key: "build-key".into(),
            api_secret: "build-secret".into(),
        };
        let session = AuthSession {
            key: "dummy-session".into(),
            username: None,
        };
        let creds = LastFmCredentials::new(&cfg, session, true);
        let vault = MemVault::unavailable();
        let dir = tempfile::tempdir().unwrap();
        save_in(&vault, Some(dir.path()), false, &creds).unwrap();
        let json = std::fs::read_to_string(fallback_path(dir.path())).unwrap();
        assert!(!json.contains("build-key") && !json.contains("build-secret"));
        let saved = load_in(&vault, Some(dir.path()), false).unwrap();
        assert!(saved.config(None).is_none());
        let other = ScrobbleConfig {
            api_key: "other-key".into(),
            api_secret: "other-secret".into(),
        };
        assert!(saved.config(Some(&other)).is_none());
        let restored = saved.config(Some(&cfg)).unwrap();
        assert_eq!(restored.api_secret, cfg.api_secret);
        assert_eq!(saved.session_key, "dummy-session");
    }

    #[test]
    fn legacy_personal_credentials_survive_a_configured_build() {
        let raw = br#"{"api_key":"personal","api_secret":"personal-secret","session_key":"sk"}"#;
        let vault = MemVault::ok(Some(raw.to_vec()));
        let saved = load_in(&vault, None, false).unwrap();
        let built_in = ScrobbleConfig {
            api_key: "built-in".into(),
            api_secret: "other".into(),
        };
        assert!(!saved.is_built_in());
        for cfg in [None, Some(&built_in)] {
            let restored = saved.config(cfg).unwrap();
            assert_eq!(restored.api_key, "personal");
            assert_eq!(restored.api_secret, "personal-secret");
        }
    }

    #[test]
    fn keyring_save_load_clear_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let vault = MemVault::ok(None);
        let creds = sample_creds("sk-keyring");

        save_in(&vault, Some(dir.path()), false, &creds).unwrap();
        assert!(!fallback_path(dir.path()).exists());
        assert_eq!(load_in(&vault, Some(dir.path()), false), Some(creds));

        clear_in(&vault, Some(dir.path()), false);
        assert!(load_in(&vault, Some(dir.path()), false).is_none());
    }

    #[test]
    fn fallback_file_round_trips_with_strict_permissions() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lyra");
        let vault = MemVault::unavailable();
        let creds = sample_creds("sk-fallback");

        save_in(&vault, Some(&dir), false, &creds).unwrap();
        assert_eq!(load_in(&vault, Some(&dir), false), Some(creds));

        // Ensure atomic write left no temporary files behind.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![FALLBACK_FILE.to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "config directory must be 0700");
            let file_mode = std::fs::metadata(fallback_path(&dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "lastfm.json must be 0600");
        }

        // Headless runs never load or touch stored credentials.
        assert!(load_in(&vault, Some(&dir), true).is_none());

        clear_in(&vault, Some(&dir), false);
        assert!(load_in(&vault, Some(&dir), false).is_none());
    }

    #[test]
    fn newer_fallback_beats_stale_keyring_and_clear_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let old = encode(&sample_creds("sk-old"), 1, false).unwrap();
        let vault = MemVault {
            inner: std::sync::Mutex::new(MemState {
                secret: Some(old),
                fail_write: true,
                fail_read: false,
                fail_delete: true,
            }),
        };

        let fresh = sample_creds("sk-fresh");
        save_in(&vault, Some(dir.path()), false, &fresh).unwrap();
        assert_eq!(load_in(&vault, Some(dir.path()), false), Some(fresh));

        clear_in(&vault, Some(dir.path()), false);
        assert!(
            load_in(&vault, Some(dir.path()), false).is_none(),
            "failed keyring delete must not resurrect disconnected Last.fm credentials"
        );
    }

    #[test]
    fn keyring_save_removes_fallback_and_rejects_incomplete_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let vault_down = MemVault::unavailable();
        save_in(&vault_down, Some(dir.path()), false, &sample_creds("sk-1")).unwrap();
        assert!(fallback_path(dir.path()).exists());

        let vault_up = MemVault::ok(None);
        let updated = sample_creds("sk-2");
        save_in(&vault_up, Some(dir.path()), false, &updated).unwrap();
        assert!(!fallback_path(dir.path()).exists());
        assert_eq!(load_in(&vault_up, Some(dir.path()), false), Some(updated));

        let incomplete = LastFmCredentials {
            built_in_key_id: None,
            api_key: "key".into(),
            api_secret: "".into(),
            session_key: "sk".into(),
            username: None,
        };
        assert!(save_in(&vault_up, Some(dir.path()), false, &incomplete).is_err());
    }
}
