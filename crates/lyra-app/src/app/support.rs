//! When Lyra asks for a donation: once after an update, and not again for a while.

#[cfg(feature = "real")]
use std::io::{self, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "real")]
use lyra_core::PlayerState;
use rune::Tx;

use super::{Load, Lyra, Saved};
use crate::update::CURRENT;

/// Updates can come days apart. The request does not.
const ASK_AGAIN: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long the envelope lies there closed, in seconds.
const SEALED: f64 = 0.8;

pub(super) fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// What the envelope of the request does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// It is above the window.
    #[default]
    Away,
    /// It falls in and lies there closed.
    Here,
    /// It opens, and the letter comes out.
    Open,
}

/// The request for a donation in this launch.
pub(super) struct Request {
    open: bool,
    seen: bool,
    /// When the envelope was first drawn, and then when it began to fall: the app's clock and the
    /// frame.
    shown: Option<(f64, u64)>,
    stage: Stage,
    /// When one was last on screen, in Unix seconds.
    asked: u64,
    /// The Lyra that ran before this one.
    from: Option<String>,
}

impl Request {
    /// Never asks in the first launch of a new installation.
    pub fn new(saved: &Saved, now: u64) -> Self {
        let from = saved.last_version.clone();
        let updated = from
            .as_deref()
            .is_some_and(|version| version.is_empty() || crate::update::newer(version, CURRENT));
        // A clock that was set back must not put it off for years.
        let rested = now.abs_diff(saved.support_asked) >= ASK_AGAIN.as_secs();
        Self {
            open: updated && rested,
            seen: false,
            shown: None,
            stage: Stage::Away,
            asked: saved.support_asked,
            from,
        }
    }
}

impl Lyra {
    /// Whether the request is on screen. It waits for the full window, and until it is known
    /// that the first setup is not needed.
    pub fn asks_for_support(&self) -> bool {
        let checked = !matches!(self.settings.lossless, Load::Idle | Load::Loading);
        self.support.open && checked && !self.mini.active && !crate::ui::first_run::shows(self)
    }

    /// Counts the request once it is on screen, however Lyra is closed after that.
    pub fn note_support_prompt(&mut self) {
        if !self.support.seen && self.asks_for_support() {
            self.support.seen = true;
            self.support.asked = now();
            self.save_soon();
        }
    }

    /// Lets the envelope fall in, and opens it a moment later. True when it does either.
    pub fn tick_support(&mut self, t: f64, tx: &mut Tx) -> bool {
        // A window in the tray or minimized shows it once it is back.
        if !self.render_active() || !tx.window_visible() {
            return false;
        }
        self.note_support_prompt();
        if self.support.stage == Stage::Open || !self.asks_for_support() {
            return false;
        }
        if self.support.shown.is_none() {
            #[cfg(feature = "real")]
            self.play_letter_sound();
        }
        match self.move_envelope(t, tx.frame_id()) {
            Ok(()) => {
                if self.support.stage == Stage::Here {
                    tx.wake_after(Duration::from_secs_f64(SEALED));
                }
                true
            }
            Err(left) => {
                tx.wake_after(Duration::from_secs_f64(left));
                false
            }
        }
    }

    /// The next stage, or how long it still takes.
    fn move_envelope(&mut self, t: f64, frame: u64) -> Result<(), f64> {
        let (shown, drawn) = *self.support.shown.get_or_insert((t, frame));
        if self.support.stage == Stage::Away {
            // It has to be drawn above the window once before it can fall.
            if frame == drawn {
                return Err(0.0);
            }
            self.support.shown = Some((t, frame));
            self.support.stage = Stage::Here;
            return Ok(());
        }
        let left = SEALED - (t - shown);
        if left > 0.0 {
            return Err(left);
        }
        self.support.stage = Stage::Open;
        Ok(())
    }

    /// The sound of the envelope and its letter, from when the envelope comes up. Not over music,
    /// and not where bit-perfect audio is on: its devices are often set to full volume.
    #[cfg(feature = "real")]
    fn play_letter_sound(&mut self) {
        let quiet = self.be.mock
            || self.reduce_motion
            || self.volume <= 0.0
            || self.bit_perfect_enabled()
            || matches!(
                self.status.state,
                PlayerState::Playing | PlayerState::Loading
            );
        if quiet {
            return;
        }
        let (volume, target) = (self.volume, self.output_device.clone());
        let ticket = lyra_player::sound::ticket();
        self.spawn(
            "letter sound",
            move |_| {
                let played = tempfile::NamedTempFile::new().and_then(|mut file| {
                    file.write_all(include_bytes!("../../assets/sounds/letter.mp3"))?;
                    lyra_player::sound::play(ticket, file.path(), volume, target)
                        .map_err(io::Error::other)
                });
                if let Err(e) = played {
                    log::debug!("letter sound: {e}");
                }
            },
            |_, ()| false,
        );
    }

    #[cfg(test)]
    pub fn unseal_support_prompt(&mut self) {
        self.support.stage = Stage::Open;
    }

    pub fn support_stage(&self) -> Stage {
        self.support.stage
    }

    /// Shows the request, for snapshots.
    pub fn show_support_prompt(&mut self) {
        self.support.open = true;
    }

    pub fn close_support_prompt(&mut self) {
        #[cfg(feature = "real")]
        lyra_player::sound::stop();
        self.support.open = false;
        self.upi_open = false;
    }

    pub(super) fn support_asked_at(&self) -> u64 {
        self.support.asked
    }

    /// The version for the settings. One that has yet to ask keeps the older one, to do so in the
    /// next launch.
    pub(super) fn version_to_save(&self) -> Option<String> {
        if self.support.open && !self.support.seen {
            self.support.from.clone()
        } else {
            Some(CURRENT.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::prefs::saved_from_value;
    use crate::backend::Backend;

    #[test]
    fn a_donation_is_asked_for_after_an_update_and_at_most_once_a_month() {
        let month = ASK_AGAIN.as_secs();
        let asks = |version: Option<&str>, asked, now| {
            let saved = Saved {
                last_version: version.map(Into::into),
                support_asked: asked,
                ..Saved::default()
            };
            Request::new(&saved, now).open
        };
        assert!(!asks(None, 0, 2 * month), "a new installation");
        assert!(!asks(Some(CURRENT), 0, 2 * month), "no update");
        assert!(!asks(Some("99.0.0"), 0, 2 * month), "downgrade");
        assert!(
            !asks(Some("not-a-version"), 0, 2 * month),
            "invalid version"
        );
        if !CURRENT.contains('-') {
            let prerelease = format!("{CURRENT}-beta.1");
            assert!(
                asks(Some(&prerelease), 0, 2 * month),
                "pre-release to release"
            );
        }
        assert!(asks(Some("0.0.1"), 0, 2 * month));
        assert!(!asks(Some("0.0.1"), month + 1, 2 * month));
        assert!(asks(Some("0.0.1"), month, 2 * month));
        assert!(asks(Some("0.0.1"), 9 * month, 2 * month), "clock set back");

        // Settings written before Lyra kept its version there.
        let old = saved_from_value(&serde_json::json!({ "volume": 0.5 }));
        assert!(Request::new(&old, 2 * month).open);
    }

    #[test]
    fn the_envelope_lies_closed_for_a_moment_however_slow_the_frames_are() {
        let updated = Saved {
            last_version: Some("0.0.1".into()),
            ..Saved::default()
        };
        let mut app = Lyra::new(Backend::mock(), updated);
        app.sync = true;
        app.boot();
        let mut stage = |t, frame| {
            let _ = app.move_envelope(t, frame);
            app.support_stage()
        };
        assert_eq!(stage(10.0, 1), Stage::Away);
        assert_eq!(stage(10.0, 1), Stage::Away, "a second poll in that frame");
        assert_eq!(stage(13.0, 2), Stage::Here);
        assert_eq!(stage(13.5, 3), Stage::Here);
        assert_eq!(stage(13.9, 4), Stage::Open);
    }

    #[test]
    fn a_donation_request_counts_from_when_it_is_seen() {
        let updated = Saved {
            last_version: Some("0.0.1".into()),
            ..Saved::default()
        };
        let mut app = Lyra::new(Backend::mock(), updated);
        app.sync = true;
        app.boot();
        // The MiniPlayer has no room for it, so the next launch asks.
        app.mini.active = true;
        app.note_support_prompt();
        assert_eq!(app.version_to_save().as_deref(), Some("0.0.1"));
        assert_eq!(app.support_asked_at(), 0);

        // Quitting while it is open counts too.
        app.mini.active = false;
        app.note_support_prompt();
        assert!(app.asks_for_support());
        assert_eq!(app.version_to_save().as_deref(), Some(CURRENT));
        assert!(app.support_asked_at() > 0);
        app.close_support_prompt();
        assert!(!app.asks_for_support());
    }
}
