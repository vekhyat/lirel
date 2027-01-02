//! Read-only browsing of the signed-in account's nested Apple Music playlist folders.
//!
//! The tree loads off the UI thread under both the catalog generation and account epoch.
//! Failures leave the existing playlists usable in their flat sidebar/list fallback.

use std::collections::{HashMap, HashSet};

use lyra_core::PlaylistFolder;

use super::{AccountUi, Load, Lyra};

impl Lyra {
    fn playlist_folder_hydration_current(&self) -> bool {
        self.folder_hydration == Some(self.library_hydration_key())
    }

    pub fn hydrate_playlist_folders(&mut self) {
        let signed_in = self.settings.creds.signed_in()
            || (self.be.mock && matches!(self.settings.account, AccountUi::SignedIn { .. }));
        if self.offline_mode
            || !self.can_spawn()
            || !self.be.catalog.supports_playlist_folders()
            || !signed_in
        {
            return;
        }
        // Avoid walking the whole tree again while the current catalog/account epoch already
        // loaded or is loading it. Refresh, library mutations and account changes advance the
        // epoch tokens (or reset the slot), forcing a fresh walk only when needed.
        if !self.startup.force_refresh
            && self.playlist_folder_hydration_current()
            && matches!(self.playlist_folders, Load::Ready(_) | Load::Loading)
        {
            return;
        }
        self.playlist_folder_seq = self.playlist_folder_seq.wrapping_add(1);
        let seq = self.playlist_folder_seq;
        let catalog_epoch = self.catalog_gen;
        let account_epoch = self.settings.epoch();
        self.folder_hydration = Some(self.library_hydration_key());
        if self.playlist_folders.ready().is_none() {
            self.playlist_folders = Load::Loading;
            self.bump_playlist_folder_revision();
        }
        self.spawn(
            "playlist folders",
            move |be| be.catalog.library_playlist_folders(),
            move |s, result| {
                s.finish_playlist_folder_hydration(catalog_epoch, account_epoch, seq, result)
            },
        );
    }

    fn finish_playlist_folder_hydration(
        &mut self,
        catalog_epoch: u64,
        account_epoch: super::account::AccountEpoch,
        seq: u64,
        result: lyra_core::Result<Vec<PlaylistFolder>>,
    ) -> bool {
        if catalog_epoch != self.catalog_gen
            || seq != self.playlist_folder_seq
            || !account_epoch.current()
            || !self.playlist_folder_hydration_current()
        {
            return false;
        }
        match result {
            Ok(folders) => {
                let ids: HashSet<&str> = folders.iter().map(|folder| folder.id.as_str()).collect();
                self.open_playlist_folders
                    .retain(|id| ids.contains(id.as_str()));
                self.playlist_folders = Load::Ready(folders);
                self.bump_playlist_folder_revision();
                true
            }
            Err(err) => {
                log::debug!("playlist folders unavailable: {err}");
                if self.playlist_folders.ready().is_some() {
                    return false;
                }
                self.playlist_folders = Load::Failed(err.to_string());
                self.bump_playlist_folder_revision();
                true
            }
        }
    }

    fn bump_playlist_folder_revision(&mut self) {
        self.playlist_folder_revision = self.playlist_folder_revision.wrapping_add(1);
    }

    pub fn toggle_playlist_folder(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        if !self.open_playlist_folders.remove(id) {
            self.open_playlist_folders.insert(id.to_string());
        }
        self.bump_playlist_folder_revision();
    }

    pub fn is_playlist_folder_open(&self, id: &str) -> bool {
        self.open_playlist_folders.contains(id)
    }

    pub fn playlist_folder_revision(&self) -> u64 {
        self.playlist_folder_revision
    }

    /// Folders reachable from the root in a safe order, with a cycle/depth guard even if a
    /// custom catalog returns malformed parent links.
    pub fn reachable_playlist_folders(&self) -> Vec<(&PlaylistFolder, usize)> {
        let Some(folders) = self.playlist_folders.ready() else {
            return Vec::new();
        };
        let mut by_parent: HashMap<Option<&str>, Vec<&PlaylistFolder>> = HashMap::new();
        for folder in folders {
            if folder.id.trim().is_empty() {
                continue;
            }
            by_parent
                .entry(folder.parent.as_deref())
                .or_default()
                .push(folder);
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        collect_level(&by_parent, None, 0, &mut seen, &mut out);
        out
    }

    /// Playlist IDs present in any reachable folder. Unreachable/cyclic entries remain in the
    /// flat fallback instead of disappearing.
    pub fn filed_playlist_ids(&self) -> HashSet<&str> {
        self.reachable_playlist_folders()
            .into_iter()
            .flat_map(|(folder, _)| folder.playlists.iter().map(String::as_str))
            .collect()
    }

    pub fn has_playlist_folders(&self) -> bool {
        !self.reachable_playlist_folders().is_empty()
    }

    pub(super) fn reset_playlist_folder_state_for_account(&mut self) {
        self.playlist_folders = Load::Idle;
        self.open_playlist_folders.clear();
        self.playlist_folder_seq = self.playlist_folder_seq.wrapping_add(1);
        self.folder_hydration = None;
        self.bump_playlist_folder_revision();
    }
}

fn collect_level<'a>(
    by_parent: &HashMap<Option<&'a str>, Vec<&'a PlaylistFolder>>,
    parent: Option<&'a str>,
    depth: usize,
    seen: &mut HashSet<&'a str>,
    out: &mut Vec<(&'a PlaylistFolder, usize)>,
) {
    if depth >= 64 {
        return;
    }
    let Some(children) = by_parent.get(&parent) else {
        return;
    };
    for folder in children {
        let id = folder.id.as_str();
        if !seen.insert(id) {
            continue;
        }
        out.push((folder, depth));
        collect_level(by_parent, Some(id), depth + 1, seen, out);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lyra_core::PlaylistFolder;
    use lyra_core::mock::MockCatalog;

    use crate::app::{Load, Lyra, Saved};
    use crate::backend::Backend;

    fn app_with_mock_folders(folders: Vec<PlaylistFolder>, fail: bool) -> (Lyra, Arc<MockCatalog>) {
        let mock = Arc::new(MockCatalog::default());
        mock.set_playlist_folders(folders);
        mock.set_playlist_folders_failure(fail);
        let mut be = Backend::mock();
        be.catalog = mock.clone();
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.boot();
        app.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        (app, mock)
    }

    fn app_with_folders(folders: Vec<PlaylistFolder>, fail: bool) -> Lyra {
        app_with_mock_folders(folders, fail).0
    }

    fn folder(id: &str, name: &str, parent: Option<&str>, playlists: &[&str]) -> PlaylistFolder {
        PlaylistFolder {
            id: id.into(),
            name: name.into(),
            parent: parent.map(str::to_string),
            playlists: playlists.iter().map(|id| (*id).to_string()).collect(),
        }
    }

    #[test]
    fn hydration_orders_nested_folders_and_preserves_flat_pins_and_order() {
        let folders = vec![
            folder("p.rock", "Rock", None, &["p.a"]),
            folder("p.old", "Old", Some("p.rock"), &["p.b"]),
            folder("p.deep", "Deep", Some("p.old"), &["p.c"]),
            folder("p.empty", "Empty", None, &[]),
            folder("p.song", "Song", None, &["pl-0"]),
        ];
        let mut app = app_with_folders(folders, false);
        app.lib_playlists = Load::Ready(app.be.catalog.library_playlists().unwrap());
        app.toggle_playlist_pin("pl-0");
        let pinned = app.pinned_playlists.clone();
        app.playlist_order = vec!["pl-4".into(), "pl-2".into()];
        let local_order = app.playlist_order.clone();

        app.hydrate_playlist_folders();
        let rows = app.reachable_playlist_folders();
        assert_eq!(
            rows.iter()
                .map(|(folder, depth)| (folder.id.as_str(), *depth))
                .collect::<Vec<_>>(),
            [
                ("p.rock", 0),
                ("p.old", 1),
                ("p.deep", 2),
                ("p.empty", 0),
                ("p.song", 0),
            ]
        );
        assert!(app.has_playlist_folders());
        assert!(app.filed_playlist_ids().contains("p.c"));
        assert_eq!(app.pinned_playlists, pinned, "pins stay untouched");
        assert_eq!(app.playlist_order, local_order, "local order stays local");

        // Expanding and collapsing are local view state only.
        assert!(!app.is_playlist_folder_open("p.deep"));
        app.toggle_playlist_folder("p.deep");
        assert!(app.is_playlist_folder_open("p.deep"));
        let rev = app.playlist_folder_revision();
        app.toggle_playlist_folder("p.deep");
        assert!(!app.is_playlist_folder_open("p.deep"));
        assert_ne!(app.playlist_folder_revision(), rev);
    }

    #[test]
    fn cycles_and_unknown_parents_are_guarded_and_failed_hydration_keeps_flat_fallback() {
        let cyclic = vec![
            folder("p.a", "A", None, &["p.1"]),
            folder("p.b", "B", Some("p.a"), &["p.2"]),
            folder("p.c", "Cycle", Some("p.b"), &["p.3"]),
        ];
        let mut app = app_with_folders(cyclic, false);
        app.hydrate_playlist_folders();
        // UI walker uses its own visited/depth guard even if a catalog returns a cycle.
        app.playlist_folders = Load::Ready(vec![
            folder("p.a", "A", None, &["p.1"]),
            folder("p.b", "B", Some("p.a"), &["p.2"]),
            folder("p.a", "Duplicate", Some("p.b"), &["p.3"]),
            folder("p.orphan", "Orphan", Some("p.missing"), &["p.4"]),
        ]);
        let rows = app.reachable_playlist_folders();
        assert_eq!(
            rows.iter()
                .map(|(folder, depth)| (folder.id.as_str(), *depth))
                .collect::<Vec<_>>(),
            [("p.a", 0), ("p.b", 1)]
        );
        assert!(!app.filed_playlist_ids().contains("p.4"));
        app.open_playlist_folders.insert("p.a".into());
        app.hydrate_playlist_folders();
        assert!(
            app.is_playlist_folder_open("p.a"),
            "still present keeps open"
        );

        // Failing first load falls back to flat playlists and a Failed (non-blocking) state.
        let mut failed = app_with_folders(Vec::new(), true);
        failed.hydrate_playlist_folders();
        assert!(matches!(failed.playlist_folders, Load::Failed(_)));
        assert!(!failed.has_playlist_folders());
        failed.lib_playlists = Load::Ready(failed.be.catalog.library_playlists().unwrap());
        assert!(
            !failed.ordered_playlists().is_empty(),
            "flat fallback remains"
        );

        // A later refresh failure keeps the already-loaded tree.
        let mut keep = app_with_folders(vec![folder("p.keep", "Keep", None, &["p.1"])], false);
        keep.hydrate_playlist_folders();
        // A fresh failing backend preserves a previously loaded tree on refresh.
        let mut unavailable = app_with_folders(Vec::new(), true);
        unavailable.playlist_folders = keep.playlist_folders.clone();
        unavailable.hydrate_playlist_folders();
        assert!(
            unavailable.has_playlist_folders(),
            "old tree kept on failure"
        );
    }

    #[test]
    fn signout_and_account_switch_clear_folders_and_ignore_stale_completion() {
        let mut app = app_with_folders(vec![folder("p.rock", "Rock", None, &["p.1"])], false);
        app.hydrate_playlist_folders();
        app.toggle_playlist_folder("p.rock");
        assert!(app.has_playlist_folders());
        app.defer_spawns = true;
        app.startup.force_refresh = true;
        app.hydrate_playlist_folders();
        app.startup.force_refresh = false;
        let stale = app.deferred_spawns.remove(0);
        app.sign_out();
        assert!(matches!(app.playlist_folders, Load::Idle));
        assert!(app.open_playlist_folders.is_empty());
        app.deferred_spawns.remove(0)(&mut app);
        stale(&mut app);
        assert!(matches!(app.playlist_folders, Load::Idle));
        assert!(app.open_playlist_folders.is_empty());

        app.reload_for_account();
        assert!(matches!(app.playlist_folders, Load::Idle));
        assert!(app.open_playlist_folders.is_empty());
    }

    #[test]
    fn hydration_guards_skip_loaded_and_loading_and_rewalk_after_invalidation() {
        let folders = vec![folder("p.base", "Base", None, &["p.1"])];
        let (mut app, mock) = app_with_mock_folders(folders, false);
        app.defer_spawns = true;
        app.hydrate_playlist_folders();
        assert!(matches!(app.playlist_folders, Load::Loading));
        assert_eq!(app.deferred_spawns.len(), 1);
        app.hydrate_playlist_folders();
        assert_eq!(
            app.deferred_spawns.len(),
            1,
            "a loading folder walk must not be restarted"
        );
        app.deferred_spawns.remove(0)(&mut app);
        assert!(matches!(app.playlist_folders, Load::Ready(_)));
        app.hydrate_playlist_folders();
        assert_eq!(
            app.deferred_spawns.len(),
            0,
            "a loaded folder tree must not be rewalked"
        );

        app.defer_spawns = false;
        // A library mutation advances the library epoch and invalidates the loaded guard.
        mock.set_playlist_folders(vec![folder("p.mut", "Mutated", None, &["p.2"])]);
        app.library_changed();
        app.hydrate_playlist_folders();
        let ids: Vec<&str> = app
            .reachable_playlist_folders()
            .iter()
            .map(|(f, _)| f.id.as_str())
            .collect();
        assert_eq!(ids, ["p.mut"], "mutation replaces the stale folder tree");

        // A manual refresh invalidates the guard and replaces the tree.
        mock.set_playlist_folders(vec![folder("p.ref", "Refreshed", None, &["p.3"])]);
        app.refresh();
        let ids: Vec<&str> = app
            .reachable_playlist_folders()
            .iter()
            .map(|(f, _)| f.id.as_str())
            .collect();
        assert_eq!(ids, ["p.ref"], "refresh replaces the stale folder tree");

        // Account switch resets the guard and can load the next account's tree once.
        app.sign_out();
        assert!(matches!(app.playlist_folders, Load::Idle));
        app.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        mock.set_playlist_folders(vec![folder("p.acct", "Account", None, &["p.4"])]);
        app.hydrate_playlist_folders();
        let ids: Vec<&str> = app
            .reachable_playlist_folders()
            .iter()
            .map(|(f, _)| f.id.as_str())
            .collect();
        assert_eq!(ids, ["p.acct"], "account switch reloads playlist folders");
    }
}
