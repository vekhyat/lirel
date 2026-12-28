//! Files only the user can read, and the ones Lyra keeps its history and queues in.

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Serialize, de::DeserializeOwned};

/// Creates `dir` and its parents for the user only (0700), or tightens it when it exists. On
/// Windows the user's profile folder is private already.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)?;
    set_mode(dir, 0o700)
}

/// Takes a file that exists, and its folder, away from other users.
pub fn tighten(path: &Path) {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        let _ = set_mode(path, 0o600);
        let _ = set_mode(folder(path), 0o700);
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(path)?.permissions().mode() & 0o777 != mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn folder(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Writes a file for the user only (0600), in a private folder. It is complete or, after a
/// failure or a crash, as it was before.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write(path, bytes, true)
}

/// [`write_private`] without waiting for the disk, for files that can be made again.
pub fn write_private_cache(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write(path, bytes, false)
}

fn write(path: &Path, bytes: &[u8], sync: bool) -> io::Result<()> {
    let dir = folder(path);
    private_dir(dir)?;
    // A temporary file starts as 0600.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    if sync {
        file.as_file().sync_all()?;
    }
    crate::persist(file, path)
}

type Encode = Box<dyn FnOnce() -> serde_json::Result<Vec<u8>> + Send>;

/// A JSON file that is read once and then always written whole, so it must never be written by
/// someone who couldn't read it. [`StateFile::open`] sees to that: it moves a damaged file to
/// `<name>.bak`, and refuses every write to one it can't read.
///
/// Clones share the file. Writes happen one at a time and the newest value wins.
#[derive(Clone, Default)]
pub struct StateFile(Arc<Shared>);

#[derive(Default)]
struct Shared {
    /// `None` keeps nothing.
    path: Option<PathBuf>,
    /// Why the file must not be written.
    refused: Mutex<Option<String>>,
    queued: Mutex<Option<Encode>>,
    writing: Mutex<()>,
}

impl fmt::Debug for StateFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateFile")
            .field("path", &self.0.path)
            .field("refused", &*lock(&self.0.refused))
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl StateFile {
    /// Keeps nothing: every write succeeds and goes nowhere.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The value in the file, or `None` when there is no usable one, and the file to save to.
    pub fn open<T: DeserializeOwned>(path: PathBuf) -> (Option<T>, Self) {
        tighten(&path);
        let mut refused = None;
        let value = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(value) => Some(value),
                Err(err) => {
                    log::warn!("{} is damaged: {err}", path.display());
                    if let Err(err) = std::fs::rename(&path, backup(&path)) {
                        refused = Some(format!("couldn't move {} away: {err}", path.display()));
                    }
                    None
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                refused = Some(format!("couldn't read {}: {err}", path.display()));
                None
            }
        };
        if let Some(why) = &refused {
            log::warn!("{why}. Changes to it won't be saved.");
        }
        let shared = Shared {
            path: Some(path),
            refused: Mutex::new(refused),
            ..Shared::default()
        };
        (value, Self(Arc::new(shared)))
    }

    /// Whether anything is kept on disk at all.
    pub fn on_disk(&self) -> bool {
        self.0.path.is_some()
    }

    /// Copies the file to `<name>.bak`, before a save drops parts of it that weren't understood.
    pub fn back_up(&self) -> io::Result<()> {
        match self.target()? {
            Some(path) => write_private(&backup(path), &std::fs::read(path)?),
            None => Ok(()),
        }
    }

    pub fn save<T: Serialize>(&self, value: &T) -> io::Result<()> {
        let _writing = lock(&self.0.writing);
        lock(&self.0.queued).take();
        self.write(&serde_json::to_vec(value)?)
    }

    /// Deletes the file because nothing in it is needed any more. One that couldn't be read stays.
    pub fn remove(&self) -> io::Result<()> {
        let _writing = lock(&self.0.writing);
        lock(&self.0.queued).take();
        self.target()?.map_or(Ok(()), delete)
    }

    /// Deletes the file and its recovery copy because the user wants what is in them gone,
    /// whether or not they could be read. Later values are saved again.
    pub fn forget(&self) -> io::Result<()> {
        let _writing = lock(&self.0.writing);
        lock(&self.0.queued).take();
        if let Some(path) = &self.0.path {
            Self::forget_at(path)?;
        }
        lock(&self.0.refused).take();
        Ok(())
    }

    /// Deletes a state file and its recovery copy without opening them. Use only when no
    /// live StateFile owns this path; otherwise use [Self::forget] to synchronize writes.
    pub fn forget_at(path: &Path) -> io::Result<()> {
        let primary = delete(path);
        let backup = backup(path);
        // Attempt both deletions even if one fails. A directory or unreadable file is
        // not silently treated as success, and ordinary remove/save retain recovery copies.
        let recovery = delete(&backup).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("couldn't delete {}: {err}", backup.display()),
            )
        });
        primary.and(recovery)
    }

    /// Leaves `value` for the next [`Self::write_queued`], in place of one still waiting.
    pub fn queue<T: Serialize + Send + 'static>(&self, value: T) {
        *lock(&self.0.queued) = Some(Box::new(move || serde_json::to_vec(&value)));
    }

    /// Encodes and writes the value that waits, if any. For a worker, and for the end of the
    /// app: when this returns, no write is under way.
    pub fn write_queued(&self) -> io::Result<()> {
        let _writing = lock(&self.0.writing);
        let queued = lock(&self.0.queued).take();
        queued.map_or(Ok(()), |encode| self.write(&encode()?))
    }

    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        self.target()?
            .map_or(Ok(()), |path| write_private(path, bytes))
    }

    fn target(&self) -> io::Result<Option<&Path>> {
        match &*lock(&self.0.refused) {
            Some(why) => Err(io::Error::other(why.clone())),
            None => Ok(self.0.path.as_deref()),
        }
    }
}

fn delete(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

fn backup(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_value_comes_back_and_only_the_user_can_read_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state/list.json");
        let (missing, file) = StateFile::open::<Vec<u32>>(path.clone());
        assert_eq!(missing, None);
        file.save(&vec![1, 2]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&path), mode(folder(&path))), (0o600, 0o700));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            StateFile::open::<Vec<u32>>(path.clone());
            assert_eq!(mode(&path), 0o600);
        }
        assert_eq!(StateFile::open(path.clone()).0, Some(vec![1, 2]));
        assert_eq!(std::fs::read_dir(folder(&path)).unwrap().count(), 1);
        file.remove().unwrap();
        file.remove().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_damaged_file_is_kept_beside_the_new_one() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("list.json");
        std::fs::write(&path, b"{half").unwrap();
        let (value, file) = StateFile::open::<Vec<u32>>(path.clone());
        assert_eq!(value, None);
        file.save(&vec![3]).unwrap();
        assert_eq!(std::fs::read(backup(&path)).unwrap(), b"{half");
        assert_eq!(StateFile::open(path).0, Some(vec![3]));
    }

    #[test]
    fn forgetting_removes_both_recovery_copy_and_current_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("activity.json");
        std::fs::write(&path, b"{half").unwrap();
        let (_, file) = StateFile::open::<Vec<u32>>(path.clone());
        file.save(&vec![3]).unwrap();
        file.queue(vec![4]);
        file.forget().unwrap();
        file.write_queued().unwrap();
        assert!(!path.exists());
        assert!(!backup(&path).exists());
        file.forget().unwrap();
        file.save(&vec![5]).unwrap();
        assert_eq!(StateFile::open(path).0, Some(vec![5]));
    }

    #[test]
    fn removing_empty_state_preserves_recovery_until_explicit_forget() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("queue.json");
        std::fs::write(&path, b"{half").unwrap();
        let (_, file) = StateFile::open::<Vec<u32>>(path.clone());
        file.remove().unwrap();
        assert!(backup(&path).exists());
        drop(file);
        StateFile::forget_at(&path).unwrap();
        assert!(!backup(&path).exists());
    }

    #[test]
    fn forgetting_reports_backup_removal_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("activity.json");
        let (_, file) = StateFile::open::<Vec<u32>>(path.clone());
        file.save(&vec![1]).unwrap();
        std::fs::create_dir(backup(&path)).unwrap();
        assert!(file.forget().is_err());
        assert!(!path.exists());
        std::fs::remove_dir(backup(&path)).unwrap();
        file.forget().unwrap();
    }

    /// A link to itself can't be read by anyone, root included, but a rename still replaces it.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("list.json");
        std::os::unix::fs::symlink(&path, &path).unwrap();
        let (value, file) = StateFile::open::<Vec<u32>>(path.clone());
        assert_eq!(value, None);
        file.queue(vec![1]);
        assert!(file.write_queued().is_err());
        assert!(file.save(&vec![1]).is_err());
        assert!(file.remove().is_err());
        assert!(path.is_symlink());

        // Unless the user wants it gone.
        file.forget().unwrap();
        assert!(!path.is_symlink());
        file.save(&vec![2]).unwrap();
        assert_eq!(StateFile::open(path).0, Some(vec![2]));
    }

    /// A folder in the file's place can be neither read nor deleted as a file.
    #[test]
    fn a_file_that_cannot_be_deleted_stays_protected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("list.json");
        std::fs::create_dir(&path).unwrap();
        let (_, file) = StateFile::open::<Vec<u32>>(path);
        let refused = file.save(&vec![1]).unwrap_err().to_string();
        assert!(file.forget().is_err());
        assert_eq!(file.save(&vec![1]).unwrap_err().to_string(), refused);
    }

    #[test]
    fn the_newest_value_wins() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("list.json");
        let (_, file) = StateFile::open::<Vec<u32>>(path.clone());
        let saved = || StateFile::open::<Vec<u32>>(path.clone()).0;
        file.queue(vec![1]);
        file.queue(vec![2]);
        file.clone().write_queued().unwrap();
        assert_eq!(saved(), Some(vec![2]));
        file.queue(vec![3]);
        file.save(&vec![4]).unwrap();
        file.write_queued().unwrap();
        assert_eq!(saved(), Some(vec![4]));
    }
}
