//! The Software Update card's state: checking GitHub for a newer Lyra, installing it, and
//! restarting into it.

use std::time::Duration;

use rune::Tx;

use super::{Lyra, Toast};
use crate::update::{self, Install, Release};

/// How often a long-running Lyra checks again.
const RECHECK_SECS: f64 = 12.0 * 60.0 * 60.0;

#[derive(Clone, Debug, Default)]
pub enum UpdateUi {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Installing(Release, crate::setup::Shared),
    /// Installed; takes effect after a restart.
    Ready(Release),
    Failed(String),
}

#[derive(Default)]
pub struct UpdateState {
    pub ui: UpdateUi,
    pub install: Install,
    /// `clock` of the next automatic check, when automatic checks are on.
    next_check: f64,
    /// The release a toast already announced, so a recheck does not repeat it.
    announced: Option<String>,
}

impl Lyra {
    fn updates_enabled(&self) -> bool {
        !self.sync && !self.be.mock
    }

    pub(super) fn boot_updates(&mut self) {
        if !self.updates_enabled() {
            return;
        }
        let check = self.auto_update_check && !self.offline_mode;
        if check {
            self.update.next_check = self.clock + RECHECK_SECS;
            self.update.ui = UpdateUi::Checking;
        }
        // Detect install layout (touches disk via canonicalize/tempfile) off the UI thread.
        self.spawn(
            "boot updates",
            move |_| {
                let install = Install::detect();
                log::info!("update: install kind {install:?}");
                let result = check.then(update::check);
                (install, result)
            },
            |s, (install, result)| {
                s.update.install = install;
                if let Some(result) = result {
                    s.finish_update_check(false, result);
                    return true;
                }
                false
            },
        );
    }

    /// The Check Now button.
    pub fn check_for_updates(&mut self) {
        self.check_updates(true);
    }

    /// Asks GitHub for the latest release. Does nothing while a check or install runs. An
    /// automatic check that fails stays quiet; a `manual` one shows why.
    fn check_updates(&mut self, manual: bool) {
        if self.offline_mode {
            if manual {
                self.update.ui = UpdateUi::Failed(tr!("update.offline_check").into());
            }
            return;
        }
        if !self.updates_enabled()
            || matches!(
                self.update.ui,
                UpdateUi::Checking | UpdateUi::Installing(..) | UpdateUi::Ready(_)
            )
        {
            return;
        }
        self.update.next_check = self.clock + RECHECK_SECS;
        self.update.ui = UpdateUi::Checking;
        self.spawn(
            "check for updates",
            |_| update::check(),
            move |s, result| {
                s.finish_update_check(manual, result);
                true
            },
        );
    }

    fn finish_update_check(&mut self, manual: bool, result: Result<Option<Release>, String>) {
        self.update.ui = match result {
            Ok(Some(release)) => {
                if self.update.announced.as_deref() != Some(release.version.as_str()) {
                    self.update.announced = Some(release.version.clone());
                    self.toast = Some(Toast {
                        text: tr!("update.available_toast", version = release.version),
                        kind: super::ToastKind::Info,
                        until: self.clock + 6.0,
                        action: None,
                    });
                }
                UpdateUi::Available(release)
            }
            Ok(None) => UpdateUi::UpToDate,
            Err(msg) if manual => UpdateUi::Failed(msg),
            Err(msg) => {
                log::info!("update check: {msg}");
                UpdateUi::Idle
            }
        };
    }

    pub fn install_update(&mut self) {
        if self.offline_mode {
            self.update.ui = UpdateUi::Failed(tr!("update.offline_install").into());
            return;
        }
        let UpdateUi::Available(release) = &self.update.ui else {
            return;
        };
        if !self.update.install.can_update() {
            return;
        }
        let release = release.clone();
        let install = self.update.install.clone();
        let progress = crate::setup::Shared::default();
        self.update.ui = UpdateUi::Installing(release.clone(), progress.clone());
        self.spawn(
            "install update",
            move |_| update::apply(&release, &install, &progress).map(|()| release),
            |s, result| {
                s.update.ui = match result {
                    Ok(release) => UpdateUi::Ready(release),
                    Err(msg) => UpdateUi::Failed(msg),
                };
                true
            },
        );
    }

    /// Starts the installed release and quits this one.
    pub fn restart_for_update(&mut self, tx: &mut Tx) {
        self.flush_prefs();
        match update::start_updated(&self.update.install) {
            Ok(()) => tx.quit(),
            Err(msg) => self.update.ui = UpdateUi::Failed(msg),
        }
    }

    pub fn toggle_auto_update_check(&mut self) {
        self.auto_update_check = !self.auto_update_check;
        if self.auto_update_check && matches!(self.update.ui, UpdateUi::Idle) {
            self.check_updates(false);
        }
        self.save_soon();
    }

    /// Lyra started in Offline Mode, without the first check.
    pub(super) fn start_update_checks(&mut self) {
        if self.auto_update_check && self.update.next_check == 0.0 {
            self.check_updates(false);
        }
    }

    /// Redraws the install progress and runs the periodic check. The actual update install
    /// and network check are independent background work; while the window is hidden its
    /// progress redraw timer stays asleep and no visual change is requested.
    pub fn tick_updates(&mut self, tx: &mut Tx) -> bool {
        let rendering = self.render_active() && tx.window_visible();
        if let UpdateUi::Installing(..) = self.update.ui {
            if !rendering {
                return false;
            }
            tx.wake_after(Duration::from_millis(200));
            return true;
        }
        if self.auto_update_check
            && !self.offline_mode
            && self.updates_enabled()
            && self.update.next_check > 0.0
            && self.clock >= self.update.next_check
        {
            self.check_updates(false);
            return rendering;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::Saved, backend::Backend};

    #[test]
    fn going_online_starts_the_checks_that_an_offline_start_left_out() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.be.mock = false;
        app.offline_mode = true;
        app.boot_updates();
        assert_eq!(app.update.next_check, 0.0);
        app.offline_mode = false;
        app.start_update_checks();
        assert!(app.update.next_check > app.clock);
    }

    #[test]
    fn hidden_window_gates_install_redraw_wake_but_keeps_background_update_checks() {
        use rune::{Env, Runtime};

        struct NoSave(Runtime<Lyra>);
        impl Drop for NoSave {
            fn drop(&mut self) {
                self.0.state.sync = true;
                self.0.state.prefs_save_at = None;
            }
        }

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.update.ui =
            UpdateUi::Installing(Release::preview("1.2.3"), crate::setup::Shared::default());
        app.sync = false;
        app.set_window_visible(false, &mut Tx::default());
        let mut rt = NoSave(Runtime::new(
            app,
            |_, _| rune::el(),
            (400.0, 300.0),
            Env::default(),
        ));
        rt.0.poll = Some(|s, _, tx| s.tick_updates(tx));
        rt.0.frame(0.0);
        assert!(matches!(rt.0.state.update.ui, UpdateUi::Installing(..)));
        assert_eq!(
            rt.0.next_wake(),
            None,
            "hidden install progress arms no 200 ms redraw wake"
        );
        rt.0.state.set_window_visible(true, &mut Tx::default());
        rt.0.frame(0.0);
        let wait = rt.0.next_wake().expect("visible install redraw wake armed");
        assert!(
            wait <= Duration::from_millis(220),
            "visible install progress redraw resumes at 200 ms: {wait:?}"
        );
        drop(rt);

        // A due automatic check still runs in the background while hidden, without a repaint.
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = false;
        app.be.mock = false;
        app.offline_mode = false;
        app.auto_update_check = true;
        app.update.next_check = 1.0;
        app.clock = 2.0;
        app.set_window_visible(false, &mut Tx::default());
        let mut tx = Tx::default();
        assert!(!app.tick_updates(&mut tx));
        assert!(
            matches!(app.update.ui, UpdateUi::Checking),
            "hidden poll still starts a due background update check"
        );
        assert!(app.update.next_check > app.clock);
    }
}
