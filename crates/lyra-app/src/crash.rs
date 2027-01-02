//! Persistent panic metadata for crashes that happen before any window or log exists.
//!
//! Only allowlisted, non-identifying metadata is written: event kind, Unix time, app
//! version, OS, architecture and a sanitised relative source location. Panic payloads,
//! thread names, environment paths, account data and listening data never reach the file.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

const LOG_FILE: &str = "crash.log";
const MAX_LOG_BYTES: u64 = 32 * 1024;
const ROTATED_LOGS: usize = 2;
const MAX_SOURCE_PATH_BYTES: usize = 160;

static INSTALL: Once = Once::new();
static WRITE: Mutex<()> = Mutex::new(());

thread_local! {
    static HOOK_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// XDG state path (`~/.local/state/lyra/crash.log`), matching play statistics.
pub(crate) fn default_log_path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/state")))
        .map(|dir| dir.join("lyra").join(LOG_FILE))
}

/// Installs the panic hook once. It composes with later hooks, notably the background
/// task payload capture in `app::install_panic_capture`.
pub(crate) fn install(path: Option<PathBuf>) {
    let Some(path) = path else {
        return;
    };
    INSTALL.call_once(|| {
        let previous = panic::take_hook();
        let log = CrashLog::new(path);
        panic::set_hook(Box::new(move |info| {
            let Some(_reset) = enter_hook() else {
                return;
            };
            let location = info
                .location()
                .map(|at| (at.file(), at.line(), at.column()));
            // A broken filesystem or logger must never turn one panic into a second one.
            let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                let _ = log.record(location);
            }));
            // Keep whatever diagnostic hook was installed before us (default stderr or
            // the background-task capture). Reentrant panics from it are suppressed.
            let _ = panic::catch_unwind(AssertUnwindSafe(|| previous(info)));
        }));
    });
}

struct HookReset;

impl Drop for HookReset {
    fn drop(&mut self) {
        HOOK_ACTIVE.with(|active| active.set(false));
    }
}

fn enter_hook() -> Option<HookReset> {
    if HOOK_ACTIVE.with(|active| active.replace(true)) {
        return None;
    }
    Some(HookReset)
}

struct CrashLog {
    path: PathBuf,
    max_bytes: u64,
    backups: usize,
}

impl CrashLog {
    fn new(path: PathBuf) -> Self {
        Self::with_limits(path, MAX_LOG_BYTES, ROTATED_LOGS)
    }

    fn with_limits(path: PathBuf, max_bytes: u64, backups: usize) -> Self {
        Self {
            path,
            max_bytes: max_bytes.max(1),
            backups,
        }
    }

    fn record(&self, location: Option<(&str, u32, u32)>) -> io::Result<()> {
        self.record_locked(location, &WRITE)
    }

    fn record_locked(
        &self,
        location: Option<(&str, u32, u32)>,
        lock: &Mutex<()>,
    ) -> io::Result<()> {
        let entry = format_entry(unix_time(), location);
        if entry.len() as u64 > self.max_bytes {
            return Ok(());
        }
        // Never block a panicking thread behind an in-progress crash write. A poisoned
        // lock came from a failed writer; try_lock's poison guard still lets us continue.
        let _writing = match lock.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(()),
        };
        let parent = self
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        lyra_core::files::private_dir(parent)?;
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && !meta.is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "crash log is not a regular file",
            ));
        }
        self.rotate_if_needed(entry.len() as u64)?;
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path)?;
        lyra_core::files::tighten(&self.path);
        file.write_all(entry.as_bytes())?;
        self.tighten_rotations();
        Ok(())
    }

    fn rotate_if_needed(&self, incoming: u64) -> io::Result<()> {
        let current = match fs::metadata(&self.path) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "crash log is not a regular file",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if current > self.max_bytes {
            // Never rotate a legacy oversized file into the bounded history.
            match fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            return Ok(());
        }
        if current == 0 || current.saturating_add(incoming) <= self.max_bytes {
            return Ok(());
        }
        if self.backups == 0 {
            match fs::remove_file(&self.path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        let oldest = self.backup(self.backups);
        match fs::remove_file(&oldest) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        for index in (1..self.backups).rev() {
            let from = self.backup(index);
            let to = self.backup(index + 1);
            match fs::rename(&from, &to) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        match fs::rename(&self.path, self.backup(1)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn backup(&self, index: usize) -> PathBuf {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(format!(".{index}"));
        name.into()
    }

    fn tighten_rotations(&self) {
        for index in 1..=self.backups {
            let path = self.backup(index);
            match fs::metadata(&path) {
                Ok(meta) if meta.len() > self.max_bytes => {
                    let _ = fs::remove_file(&path);
                }
                _ => lyra_core::files::tighten(&path),
            }
        }
    }
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn format_entry(time: u64, location: Option<(&str, u32, u32)>) -> String {
    let location = location.map_or_else(
        || "unknown".to_string(),
        |(file, line, column)| format_location(file, line, column),
    );
    format!(
        "event=panic time={time} version={} os={} arch={} location={location}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn format_location(file: &str, line: u32, column: u32) -> String {
    match safe_source_path(file) {
        Some(path) => format!("{path}:{line}:{column}"),
        None => "unknown".to_string(),
    }
}

/// Keeps a relative, ASCII source path only. Absolute Unix/Windows paths, drive
/// prefixes, UNC paths, traversal, control characters and arbitrary text are rejected.
fn safe_source_path(file: &str) -> Option<String> {
    if file.is_empty() || file.len() > MAX_SOURCE_PATH_BYTES || !file.is_ascii() {
        return None;
    }
    if file.starts_with('/') || file.starts_with('\\') || file.contains(':') {
        return None;
    }
    let mut path = String::with_capacity(file.len());
    for (index, component) in file.split(['/', '\\']).enumerate() {
        if component.is_empty() || component == "." || component == ".." {
            return None;
        }
        if !component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return None;
        }
        if index > 0 {
            path.push('/');
        }
        path.push_str(component);
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_location() -> Option<(&'static str, u32, u32)> {
        Some(("crates/lyra-app/src/app/mod.rs", 42, 7))
    }

    #[test]
    fn entry_has_only_allowlisted_metadata_fields() {
        let entry = format_entry(1_700_000_000, sample_location());
        assert!(entry.starts_with("event=panic time=1700000000 "));
        assert!(entry.contains(" version="));
        assert!(entry.contains(" os="));
        assert!(entry.contains(" arch="));
        assert!(entry.ends_with(" location=crates/lyra-app/src/app/mod.rs:42:7\n"));
        let keys: Vec<&str> = entry
            .trim_end()
            .split(' ')
            .map(|field| field.split_once('=').expect("key=value").0)
            .collect();
        assert_eq!(
            keys,
            ["event", "time", "version", "os", "arch", "location"],
            "only fixed metadata keys are allowed"
        );
        assert!(!entry.contains("thread"));
        assert!(!entry.contains("payload"));
        assert!(!entry.contains("message"));
        assert!(!entry.contains("account"));
    }

    #[test]
    fn location_sanitizer_rejects_absolute_paths_and_arbitrary_text() {
        for bad in [
            "/home/alice/Music/secret.rs",
            "/Users/alice/Library/key.rs",
            "C:\\Users\\alice\\AppData\\crash.rs",
            "C:/Users/alice/crash.rs",
            "\\\\server\\share\\crash.rs",
            "../outside.rs",
            "..\\outside.rs",
            "crates/../outside.rs",
            "crates/./inside.rs",
            "crates//inside.rs",
            "crates\\..\\outside.rs",
            "",
            "<anon>",
            "crates/with space.rs",
            "crates/name:stream.rs",
            "crates/\u{1b}[31m.rs",
            "crates/é.rs",
            "crates/secret-listening-history.rs\n",
        ] {
            assert_eq!(safe_source_path(bad), None, "{bad:?}");
            assert_eq!(format_location(bad, 1, 2), "unknown", "{bad:?}");
        }
        let too_long = format!("crates/{}.rs", "a".repeat(MAX_SOURCE_PATH_BYTES));
        assert_eq!(safe_source_path(&too_long), None);
        assert_eq!(
            safe_source_path("crates\\lyra-app\\src\\main.rs").as_deref(),
            Some("crates/lyra-app/src/main.rs")
        );
    }

    #[test]
    fn private_crash_log_never_contains_payload_or_absolute_context() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("state").join("crash.log");
        let log = CrashLog::new(path.clone());
        // Tests use independent write locks so parallel tests in other temp directories
        // cannot make this writer observe production contention and skip a record.
        let write = Mutex::new(());
        log.record_locked(Some(("crates/lyra-app/src/app/mod.rs", 42, 7)), &write)
            .unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("event=panic time="));
        assert!(raw.contains(&format!("version={}", env!("CARGO_PKG_VERSION"))));
        assert!(raw.contains("os="));
        assert!(raw.contains("arch="));
        assert!(raw.contains("location=crates/lyra-app/src/app/mod.rs:42:7"));
        assert!(!raw.contains(temp.path().to_string_lossy().as_ref()));
        assert!(!raw.contains("home"));
        assert!(!raw.contains("thread"));
        assert!(!raw.contains("payload"));
        let lines: Vec<_> = raw.lines().collect();
        assert_eq!(lines.len(), 1);

        // A panic-style absolute location still yields only `unknown`.
        log.record_locked(Some(("/home/alice/private/secret.rs", 9, 1)), &write)
            .unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("location=unknown\n"));
        assert!(!raw.contains("/home/alice"));
    }

    #[test]
    fn rotation_keeps_each_file_and_total_history_bounded() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("crash.log");
        let log = CrashLog::with_limits(path.clone(), 160, 2);
        let write = Mutex::new(());
        for index in 0..40 {
            log.record_locked(Some(("crates/lyra-app/src/crash.rs", index, 1)), &write)
                .unwrap();
        }
        let size = |path: &Path| fs::metadata(path).map_or(0, |meta| meta.len());
        let current = size(&path);
        let first = size(&log.backup(1));
        let second = size(&log.backup(2));
        assert!(current > 0 && current <= 160, "{current}");
        assert!(first > 0 && first <= 160, "{first}");
        assert!(second > 0 && second <= 160, "{second}");
        assert!(current + first + second <= 3 * 160);
        assert!(
            !log.backup(3).exists(),
            "history stays capped at two backups"
        );
        let latest = fs::read_to_string(&path).unwrap();
        assert!(latest.contains(":39:1"), "{latest}");
        let older = fs::read_to_string(log.backup(1)).unwrap();
        assert!(
            older.lines().all(|line| !line.contains(":39:1")),
            "the newest record is not duplicated into backups"
        );
    }

    #[test]
    fn oversized_legacy_log_is_discarded_instead_of_preserved() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("crash.log");
        fs::write(&path, vec![b'x'; 4096]).unwrap();
        let log = CrashLog::with_limits(path.clone(), 160, 2);
        let write = Mutex::new(());
        log.record_locked(sample_location(), &write).unwrap();
        assert!(fs::metadata(&path).unwrap().len() <= 160);
        assert!(
            !log.backup(1).exists(),
            "an oversized legacy file must not become a backup"
        );
    }

    #[test]
    fn write_failures_return_errors_without_panicking() {
        let temp = tempdir().unwrap();
        let write = Mutex::new(());
        // The path itself is a directory.
        let as_directory = temp.path().join("crash.log");
        fs::create_dir(&as_directory).unwrap();
        let error = CrashLog::new(as_directory).record_locked(sample_location(), &write);
        assert!(error.is_err(), "directory must be rejected");

        // A parent path that is a regular file cannot hold the log.
        let parent_file = temp.path().join("state");
        fs::write(&parent_file, b"not a directory").unwrap();
        let log = CrashLog::new(parent_file.join("crash.log"));
        assert!(
            log.record_locked(sample_location(), &write).is_err(),
            "bad parent"
        );
    }

    #[test]
    fn a_held_write_lock_skips_recording_without_blocking() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("crash.log");
        let log = CrashLog::with_limits(path.clone(), 4096, 2);
        let local = Mutex::new(());
        let held = local.lock().unwrap_or_else(|error| error.into_inner());
        log.record_locked(sample_location(), &local).unwrap();
        assert!(!path.exists(), "a contended crash log skips the write");
        drop(held);
        log.record_locked(sample_location(), &local).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn hook_reentrancy_guard_blocks_recursive_entries_until_dropped() {
        let first = enter_hook().expect("first entry");
        assert!(enter_hook().is_none(), "recursive entry is suppressed");
        drop(first);
        let second = enter_hook().expect("guard resets on drop");
        drop(second);
    }

    #[cfg(unix)]
    #[test]
    fn unix_log_and_folder_are_private_and_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let folder = temp.path().join("private");
        let path = folder.join("crash.log");
        let log = CrashLog::with_limits(path.clone(), 160, 2);
        let write = Mutex::new(());
        log.record_locked(sample_location(), &write).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&path), 0o600);

        // A pre-existing loose file is tightened before writing; rotations stay private.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        for index in 0..20 {
            log.record_locked(Some(("crates/lyra-app/src/crash.rs", index, 1)), &write)
                .unwrap();
        }
        assert_eq!(mode(&path), 0o600);
        for index in 1..=2 {
            let backup = log.backup(index);
            if backup.exists() {
                assert_eq!(mode(&backup), 0o600, "{backup:?}");
            }
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_platform_writes_the_log_without_unix_mode_calls() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("crash.log");
        let write = Mutex::new(());
        CrashLog::new(path.clone())
            .record_locked(sample_location(), &write)
            .unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains(&format!("os={}", std::env::consts::OS)));
    }

    #[test]
    fn main_installs_crash_logging_before_other_startup_work() {
        let source = include_str!("main.rs");
        let crash = source
            .find("crash::install(crash::default_log_path())")
            .expect("crash install");
        let logging = source.find("env_logger::").expect("env_logger");
        let runtime = source
            .find("lyra_player::init_runtime()")
            .expect("player runtime");
        assert!(crash < logging && crash < runtime);
    }
}
