//! The library session: the native Apple ID sign-in's DRM account token ([`link_drm_account`]),
//! checked against Apple Music API and saved in the OS credential store.
//! Every function here blocks; callers run them on workers. Tokens are never logged.
//!
//! The OS store is preferred. If it cannot be written (no Secret Service on Linux, for
//! example), the session is saved as owner-only JSON under the config directory. Each save
//! carries a generation so a newer fallback is not hidden by an older keyring entry once the
//! keyring can be read again. Sign-out writes a newer tombstone when that entry cannot be
//! deleted, so a later read cannot sign the user back in.

use std::path::{Path, PathBuf};

use lyra_core::{Credentials, DrmAccount, Error, files};

const SERVICE: &str = "dev.lyra.apple-music";
// Named for the web sign-in that came first. Kept so saved sessions still load.
const ACCOUNT: &str = "web-session";

/// Why the signed-in DRM account could not become the library session.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Apple Music API answered 401/403 to the account's token.
    Rejected,
    /// Anything else (player, network). Retrying may work.
    Failed(String),
}

/// What [`link_drm_account`] needs: `app::account::Linking` in the app, fakes in tests.
pub trait AccountServices {
    fn drm_account(&self) -> lyra_core::Result<DrmAccount>;
    /// The web developer JWT (`Authorization: Bearer …`).
    fn developer_token(&self) -> lyra_core::Result<String>;
    /// Hands credentials to the catalog and the player.
    fn apply_credentials(&self, creds: &Credentials) -> lyra_core::Result<()>;
    /// `GET /v1/me/storefront` with the applied credentials.
    fn account_storefront(&self) -> lyra_core::Result<String>;
    /// The web token in use now. It can be a newer one than was applied.
    fn token_in_use(&self) -> Option<String> {
        None
    }
}

/// Uses the DRM sign-in's Media-User-Token as the library credential, with the developer
/// token Lyra already scrapes, exactly like a web session (`Authorization: Bearer <dev>` +
/// `Media-User-Token`). `GET /v1/me/storefront` both proves Apple Music API accepts the token
/// and turns the DRM layer's numeric storefront ID into the two-letter code amp-api paths
/// take. If Apple refuses the token, the signed-out credentials are put back.
pub fn link_drm_account(svc: &impl AccountServices) -> Result<Credentials, LinkError> {
    let account = svc.drm_account().map_err(|e| match e {
        Error::Unauthorized => LinkError::Failed(tr!("account.not_finished").into()),
        e => LinkError::Failed(crate::i18n::error(&e)),
    })?;
    let developer_token = svc.developer_token().map_err(|e| {
        LinkError::Failed(tr!("account.unreachable", error = crate::i18n::error(&e)))
    })?;
    let mut creds = Credentials {
        developer_token,
        media_user_token: account.media_user_token,
        storefront: String::new(),
    };
    if !creds.signed_in() {
        return Err(LinkError::Failed(tr!("account.empty_session").into()));
    }
    svc.apply_credentials(&creds)
        .map_err(|e| LinkError::Failed(crate::i18n::error(&e)))?;
    let checked = match svc.account_storefront() {
        Ok(code) if !code.trim().is_empty() => Ok(code.trim().to_ascii_lowercase()),
        Ok(_) => Err(LinkError::Failed(tr!("account.no_storefront").into())),
        Err(Error::Unauthorized) => Err(LinkError::Rejected),
        Err(e) => Err(LinkError::Failed(crate::i18n::error(&e))),
    };
    match checked {
        Ok(code) => {
            creds.storefront = code;
            if let Some(token) = svc.token_in_use() {
                creds.developer_token = token;
            }
            svc.apply_credentials(&creds)
                .map_err(|e| LinkError::Failed(crate::i18n::error(&e)))?;
            Ok(creds)
        }
        Err(e) => {
            let _ = svc.apply_credentials(&Credentials {
                developer_token: creds.developer_token,
                ..Default::default()
            });
            Err(e)
        }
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

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredSession {
    #[serde(flatten)]
    creds: Credentials,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    forgotten: bool,
}

fn encode(creds: &Credentials, generation: u64, forgotten: bool) -> Option<Vec<u8>> {
    serde_json::to_vec(&StoredSession {
        creds: creds.clone(),
        generation,
        forgotten,
    })
    .ok()
}

fn decode(bytes: &[u8]) -> Option<StoredSession> {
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

fn read_stored(vault: &impl Vault) -> Option<StoredSession> {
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

/// Makes one change to the session at a time, and only while `is_current`: another sign-in or
/// sign-out may have come first. The keyring can take long to answer, so the check and the change
/// belong together.
pub fn change_session<T>(
    is_current: impl FnOnce() -> bool,
    change: impl FnOnce() -> T,
) -> Option<T> {
    static CHANGING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    is_current().then(change)
}

/// Requests that must not go out with the credentials of another account.
static REQUESTS: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Makes a request for the account it began with, and only while `is_current`. Another account's
/// credentials wait for it in [`install_session`]. Signing out does not, so that the saved
/// credentials are gone at once.
pub fn request_in_session<T>(
    is_current: impl FnOnce() -> bool,
    request: impl FnOnce() -> T,
) -> Option<T> {
    let _requests = REQUESTS.read().unwrap_or_else(|e| e.into_inner());
    is_current().then(request)
}

/// Like [`change_session`], for credentials that requests can be made with. Waits for the requests
/// of [`request_in_session`] first, without keeping other changes from being made meanwhile.
pub fn install_session<T>(
    is_current: impl FnOnce() -> bool,
    install: impl FnOnce() -> T,
) -> Option<T> {
    let _requests = REQUESTS.write().unwrap_or_else(|e| e.into_inner());
    change_session(is_current, install)
}

pub fn store(creds: &Credentials) {
    store_in(
        &SystemVault,
        fallback_dir().as_deref(),
        rune::is_headless(),
        creds,
    );
}

fn store_in(vault: &impl Vault, config: Option<&Path>, headless: bool, creds: &Credentials) {
    let generation = next_generation(if headless {
        0
    } else {
        current_generation(vault, config)
    });
    let Some(json) = encode(creds, generation, false) else {
        return;
    };
    match vault.write(&json) {
        Ok(()) => {
            if !headless {
                remove_fallback(config);
            }
        }
        Err(e) => {
            log::warn!("OS credential store unavailable ({e}); falling back to config file");
            if !headless {
                write_fallback(config, &json);
            }
        }
    }
}

pub fn load() -> Option<Credentials> {
    load_in(&SystemVault, fallback_dir().as_deref(), rune::is_headless())
}

fn load_in(vault: &impl Vault, config: Option<&Path>, headless: bool) -> Option<Credentials> {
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
    if winner.forgotten || !winner.creds.signed_in() {
        None
    } else {
        Some(winner.creds)
    }
}

pub fn forget() {
    forget_in(&SystemVault, fallback_dir().as_deref(), rune::is_headless());
}

fn forget_in(vault: &impl Vault, config: Option<&Path>, headless: bool) {
    if headless {
        return;
    }
    let generation = next_generation(current_generation(vault, config));
    match vault.delete() {
        Ok(()) => remove_fallback(config),
        Err(e) => {
            log::warn!("OS credential store unavailable ({e}); recording sign-out locally");
            let Some(json) = encode(&Credentials::default(), generation, true) else {
                return;
            };
            write_fallback(config, &json);
        }
    }
}

fn fallback_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("lyra"))
}

fn fallback_path(dir: &Path) -> PathBuf {
    dir.join("credentials.json")
}

fn read_fallback(dir: &Path) -> Option<StoredSession> {
    let path = fallback_path(dir);
    files::tighten(&path);
    let bytes = std::fs::read(&path).ok()?;
    decode(&bytes)
}

fn write_fallback(dir: Option<&Path>, json: &[u8]) {
    let Some(dir) = dir else { return };
    if let Err(e) = files::write_private(&fallback_path(dir), json) {
        log::warn!("couldn't save the Apple Music session: {e}");
    }
}

fn remove_fallback(dir: Option<&Path>) {
    if let Some(dir) = dir {
        let _ = std::fs::remove_file(fallback_path(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(token: &str) -> Credentials {
        Credentials {
            developer_token: "eyJhbGciOiJub25lIn0.eyJleHAiOjF9.e30".into(),
            media_user_token: token.into(),
            storefront: "us".into(),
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

    /// A backend whose DRM account and `/v1/me/storefront` answers are scripted.
    struct FakeServices {
        account: std::result::Result<DrmAccount, fn() -> Error>,
        storefront: std::result::Result<&'static str, fn() -> Error>,
        applied: std::sync::Mutex<Vec<Credentials>>,
        renewed: Option<&'static str>,
    }

    impl FakeServices {
        fn new(storefront: std::result::Result<&'static str, fn() -> Error>) -> Self {
            Self {
                account: Ok(DrmAccount {
                    media_user_token: "android-mut".into(),
                    storefront_id: "143441".into(),
                }),
                storefront,
                applied: std::sync::Mutex::new(Vec::new()),
                renewed: None,
            }
        }

        fn last_applied(&self) -> Credentials {
            self.applied.lock().unwrap().last().cloned().unwrap()
        }
    }

    impl AccountServices for FakeServices {
        fn drm_account(&self) -> lyra_core::Result<DrmAccount> {
            self.account.clone().map_err(|e| e())
        }
        fn developer_token(&self) -> lyra_core::Result<String> {
            Ok("dev-jwt".into())
        }
        fn apply_credentials(&self, creds: &Credentials) -> lyra_core::Result<()> {
            self.applied.lock().unwrap().push(creds.clone());
            Ok(())
        }
        fn account_storefront(&self) -> lyra_core::Result<String> {
            let applied = self.last_applied();
            assert_eq!(applied.developer_token, "dev-jwt");
            assert_eq!(applied.media_user_token, "android-mut");
            self.storefront.map(String::from).map_err(|e| e())
        }
        fn token_in_use(&self) -> Option<String> {
            self.renewed.map(String::from)
        }
    }

    #[test]
    fn a_web_token_renewed_during_the_check_is_kept() {
        let svc = FakeServices {
            renewed: Some("renewed-jwt"),
            ..FakeServices::new(Ok("GB"))
        };
        let creds = link_drm_account(&svc).unwrap();
        assert_eq!(creds.developer_token, "renewed-jwt");
        assert_eq!(svc.last_applied(), creds);
    }

    #[test]
    fn drm_account_becomes_the_library_session() {
        let svc = FakeServices::new(Ok("GB"));
        let creds = link_drm_account(&svc).unwrap();
        assert_eq!(creds.developer_token, "dev-jwt");
        assert_eq!(creds.media_user_token, "android-mut");
        assert_eq!(
            creds.storefront, "gb",
            "the numeric DRM storefront is resolved to a code"
        );
        assert_eq!(svc.last_applied(), creds);
    }

    #[test]
    fn a_refused_drm_token_is_rejected_and_the_session_rolled_back() {
        let svc = FakeServices::new(Err(|| Error::Unauthorized));
        assert_eq!(link_drm_account(&svc), Err(LinkError::Rejected));
        let back = svc.last_applied();
        assert!(!back.signed_in(), "the refused token must not stay applied");
        assert_eq!(back.developer_token, "dev-jwt");

        let svc = FakeServices::new(Err(|| Error::Network("offline".into())));
        assert!(
            matches!(link_drm_account(&svc), Err(LinkError::Failed(m)) if m.contains("offline"))
        );
        assert!(!svc.last_applied().signed_in());

        let mut svc = FakeServices::new(Ok("us"));
        svc.account = Err(|| Error::Unauthorized);
        assert!(matches!(link_drm_account(&svc), Err(LinkError::Failed(_))));
        assert!(svc.applied.lock().unwrap().is_empty());
    }

    #[test]
    fn a_late_sign_out_waits_for_the_change_before_it_and_checks_again() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::mpsc;
        let epoch = AtomicU64::new(1);
        let (started, wait) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                change_session(
                    || true,
                    || {
                        started.send(()).unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        epoch.store(2, Ordering::Release);
                    },
                );
            });
            wait.recv().unwrap();
            let late = change_session(|| epoch.load(Ordering::Acquire) == 1, || ());
            assert!(late.is_none(), "the new sign-in stays");
        });
    }

    #[test]
    fn new_credentials_wait_for_a_request_but_signing_out_does_not() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        let answered = AtomicBool::new(false);
        let (started, wait) = mpsc::channel();
        let (answer, answers) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                request_in_session(
                    || true,
                    move || {
                        started.send(()).unwrap();
                        // Fails instead of hanging when signing out waits.
                        let released = answers
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .is_ok();
                        assert!(released, "signing out waited for the request");
                    },
                );
                answered.store(true, Ordering::Release);
            });
            wait.recv().unwrap();
            let install = scope.spawn(|| install_session(|| true, || ()));
            // Also while another sign-in already waits for the request.
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!install.is_finished());
            assert!(change_session(|| true, || ()).is_some());
            assert!(!answered.load(Ordering::Acquire));
            answer.send(()).unwrap();
            assert!(install.join().unwrap().is_some());
        });
    }

    #[test]
    fn keyring_outage_persists_the_session_in_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let vault = MemVault::unavailable();
        store_in(&vault, Some(dir.path()), false, &creds("fresh-token"));
        let loaded = load_in(&vault, Some(dir.path()), false).expect("fallback session");
        assert_eq!(loaded.media_user_token, "fresh-token");
        assert!(!dir.path().join(".credentials.json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(load_in(&vault, Some(dir.path()), true).is_none());
    }

    #[test]
    fn newer_fallback_beats_a_stale_keyring_entry() {
        let dir = tempfile::tempdir().unwrap();
        let old = encode(&creds("old-token"), 1, false).unwrap();
        let vault = MemVault {
            inner: std::sync::Mutex::new(MemState {
                secret: Some(old),
                fail_write: true,
                fail_read: false,
                fail_delete: true,
            }),
        };
        store_in(&vault, Some(dir.path()), false, &creds("new-token"));
        let loaded = load_in(&vault, Some(dir.path()), false).expect("newer fallback");
        assert_eq!(loaded.media_user_token, "new-token");

        forget_in(&vault, Some(dir.path()), false);
        assert!(
            load_in(&vault, Some(dir.path()), false).is_none(),
            "a failed keyring delete must not resurrect the session"
        );
    }

    #[test]
    fn keyring_save_drops_the_fallback_and_old_files_still_load() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("credentials.json"),
            serde_json::to_vec(&creds("file-token")).unwrap(),
        )
        .unwrap();
        let vault = MemVault::ok(None);
        let loaded = load_in(&vault, Some(dir.path()), false).unwrap();
        assert_eq!(loaded.media_user_token, "file-token");

        store_in(&vault, Some(dir.path()), false, &creds("keyring-token"));
        assert!(!dir.path().join("credentials.json").exists());
        let loaded = load_in(&vault, Some(dir.path()), false).unwrap();
        assert_eq!(loaded.media_user_token, "keyring-token");

        forget_in(&vault, Some(dir.path()), false);
        assert!(load_in(&vault, Some(dir.path()), false).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_enforces_0700_dir_and_0600_file_and_tightens_looser_modes() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let cfg = root.path().join("lyra");
        let vault = MemVault::unavailable();

        // Fresh write creates 0700 directory and 0600 credentials file.
        store_in(&vault, Some(&cfg), false, &creds("fresh"));
        let dir_mode = std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(cfg.join("credentials.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        // Loosen permissions to simulate legacy/pre-existing state, then verify read tightens them.
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(
            cfg.join("credentials.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let loaded = load_in(&vault, Some(&cfg), false).unwrap();
        assert_eq!(loaded.media_user_token, "fresh");
        assert_eq!(
            std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(cfg.join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Loosen again and verify write also re-tightens both dir and file.
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o755)).unwrap();
        store_in(&vault, Some(&cfg), false, &creds("updated"));
        assert_eq!(
            std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(cfg.join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
