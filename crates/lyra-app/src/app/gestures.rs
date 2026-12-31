//! Gesture ownership belongs to the control under the pointer at takeoff.
//! Rune routes the rest of that contact to the accepting element. A fling is
//! never another command. Only ordinary scrolling consumes momentum.

use std::time::Duration;

use rune::{GesturePhase, MagnifyEvent, Mods, Tx, WheelEvent};

use super::{Lyra, Panel};

/// How far content scrolls for a millimetre of finger travel. All thresholds
/// below are in millimetres, because the same distance is 20 times as many
/// points on Linux as elsewhere.
///
/// Linux: libinput reports 1000 / 25.4 * 0.9 * 0.2968 = 10.5 units for a
/// millimetre (`touchpad_constant_filter`) and Rune multiplies them by 12 on
/// Wayland and by 120 / 15 = 8 on X11. That is 126 points on Wayland, 101 with
/// Hyprland's touchpad scroll factor at 0.8, and 84 on X11. macOS and Windows
/// report close to screen points; their value is an estimate.
const POINTS_PER_MM: f32 = if cfg!(target_os = "linux") {
    100.0
} else {
    4.7
};

pub(crate) const fn mm(travel: f32) -> f32 {
    travel * POINTS_PER_MM
}

/// Sideways travel before a surface starts to follow the fingers.
const SLOP: f32 = mm(1.5);
/// Total sideways travel that changes the page, track or panel.
const SWIPE: f32 = mm(12.0);
/// Travel after the slop that covers a whole song, or silence to full volume.
const SEEK_SPAN: f32 = mm(120.0);
const VOLUME_SPAN: f32 = mm(60.0);
/// Allow small diagonal drift on a two-finger scroll.
const AXIS_BIAS: f32 = 1.6;
/// Time window after a finished swipe during which trailing OS momentum is
/// swallowed instead of scrolling the page that just arrived or lay behind.
const MOMENTUM_WINDOW: f64 = 0.25;
/// X11 reports no lift. There a contact ends after a short pause. A phased
/// contact, in contrast, must lift to commit. A lost lift only cancels.
const BURST: f64 = 0.16;
const LOST_CONTACT: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Surface {
    History,
    Player,
    Inspector,
    Sidebar,
    Seek,
    Volume,
    /// The slider inside the open volume popover. Nothing scrolls behind it, so
    /// vertical movement adjusts it too.
    VolumePopover,
}

impl Surface {
    pub fn wheel(self) -> impl Fn(&mut Lyra, WheelEvent, &mut Tx) -> bool {
        move |s, e, tx| s.pan(self, e, tx)
    }
}

/// Whether `e` can only come from two fingers on a touchpad.
///
/// Wayland, macOS and Windows precision touchpads send precise deltas. X11
/// touchpads send fractions of a line. A wheel Rune recognises has `notch` set.
/// One it can't identify on X11 still moves in 120ths of a detent, which a
/// touchpad only hits by chance.
fn from_touchpad(e: &WheelEvent) -> bool {
    let off_grid =
        |ticks: Option<f32>| ticks.is_some_and(|t| (t * 120.0 - (t * 120.0).round()).abs() > 0.005);
    !e.notch
        && (e.precise || cfg!(target_os = "linux") && (off_grid(e.ticks) || off_grid(e.ticks_x)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Too little travel to tell a swipe from a scroll.
    Opening,
    /// The surface follows the fingers.
    Tracking,
    /// Cancelled, or on a disabled control. Swallowed until the fingers lift.
    Spent,
    /// Belongs to ordinary scrolling until the fingers lift.
    Scrolling,
}

/// One two-finger contact, from touchdown to lift.
#[derive(Clone, Copy)]
struct Pan {
    surface: Surface,
    stage: Stage,
    vertical: bool,
    phased: bool,
    /// Everything the contact moved since touchdown.
    travel: (f32, f32),
    /// Travel past the slop along the axis the surface follows.
    distance: f32,
    /// The control's value at touchdown, or `None` while it is disabled.
    initial: Option<f32>,
    epoch: u64,
    mini: bool,
    deadline: f64,
}

impl Pan {
    fn undecided_or_tracking(&self) -> bool {
        matches!(self.stage, Stage::Opening | Stage::Tracking)
    }

    fn touch(&mut self, now: f64) -> f64 {
        let delay = if self.phased { LOST_CONTACT } else { BURST };
        self.deadline = now + delay;
        delay
    }
}

#[derive(Clone, Copy)]
struct Pinch {
    initial: i8,
    scale: f32,
    phased: bool,
    epoch: u64,
    deadline: f64,
}

#[derive(Default)]
pub(crate) struct Gestures {
    pan: Option<Pan>,
    pinch: Option<Pinch>,
    momentum_until: Option<f64>,
}

impl Gestures {
    /// Signed progress drives feedback on the actual control, with no timer.
    pub fn pull(&self, surface: Surface) -> f32 {
        self.pan
            .filter(|p| p.surface == surface && p.stage == Stage::Tracking)
            .map_or(0.0, |p| {
                let x = p.travel.0;
                let past_slop = (x.abs() - SLOP).max(0.0);
                (past_slop / (SWIPE - SLOP)).min(1.0).copysign(x)
            })
    }

    /// Forgets the contact. `RUST_LOG=lyra::app::gestures=debug` prints how
    /// far it moved, to compare a real touchpad with [`POINTS_PER_MM`].
    fn end_contact(&mut self) {
        if let Some(p) = self.pan.take() {
            let (dx, dy) = p.travel;
            log::debug!(
                "contact on {:?} ended as {:?}: dx {dx:.0} dy {dy:.0} points, about {:.1} x {:.1} mm",
                p.surface,
                p.stage,
                dx / POINTS_PER_MM,
                dy / POINTS_PER_MM,
            );
        }
    }
}

impl Lyra {
    fn gestures_blocked(&self) -> bool {
        self.output_picker_open || self.popover_gestures_blocked()
    }

    fn popover_gestures_blocked(&self) -> bool {
        self.fullscreen
            || self.has_open_modal()
            || self.menu.is_some()
            || self.playlist_menu.is_some()
            || self.quality_popover_open
            || self.lyrics_options_open
            || self.font_menu.is_some()
            || self.sort_menu.is_some()
            || self.playlist_sort_open
            || self.row_drag.is_some()
            || self.queue_drag.is_some()
            || self.playlist_drag.is_some()
    }

    fn surface_blocked(&self, surface: Surface) -> bool {
        match surface {
            Surface::VolumePopover => !self.output_picker_open || self.popover_gestures_blocked(),
            _ => self.gestures_blocked(),
        }
    }

    fn gesture_epoch(&self, surface: Surface) -> u64 {
        match surface {
            Surface::History | Surface::Sidebar => self.nav_seq,
            Surface::Player | Surface::Seek => self.play_seq,
            Surface::Inspector => self.open_panel() as u64,
            Surface::Volume | Surface::VolumePopover => self.bit_perfect_enabled() as u64,
        }
    }

    fn open_panel(&self) -> Panel {
        if self.mini.active {
            self.mini.panel
        } else {
            self.panel
        }
    }

    fn scroll_viewport_for(&self, surface: Surface) -> Option<&'static str> {
        match surface {
            Surface::History => Some("scroll"),
            Surface::Player | Surface::Seek | Surface::Volume if !self.mini.active => {
                Some("scroll")
            }
            Surface::Sidebar => Some("sidebar-scroll"),
            Surface::Inspector => {
                if self.mini.active
                    && self.mini.style == crate::ui::mini::MiniStyle::Square
                    && self.mini.panel == Panel::Lyrics
                {
                    self.current_lyrics().map(|ly| {
                        if ly.synced {
                            crate::ui::lyrics::FS_SCROLL
                        } else {
                            "fs-lyrics-plain"
                        }
                    })
                } else {
                    Some("drawer-scroll")
                }
            }
            _ => None,
        }
    }

    fn pan_valid(&self, p: Pan) -> bool {
        !self.surface_blocked(p.surface)
            && self.mini.active == p.mini
            && self.gesture_epoch(p.surface) == p.epoch
            && !(p.surface == Surface::History && self.sidebar_overlay)
    }

    /// Whether a swipe that way has nothing to go to, so the surface should
    /// resist the pull.
    pub fn swipe_leads_nowhere(&self, surface: Surface, right: bool) -> bool {
        match surface {
            Surface::History if right => self.back.is_empty(),
            Surface::History => self.fwd.is_empty(),
            // Swiping back on the first song restarts it.
            Surface::Player => !right && !self.queue.can_next(),
            Surface::Inspector => self.open_panel() == Panel::Queue && !right,
            Surface::Sidebar => right,
            Surface::Seek | Surface::Volume | Surface::VolumePopover => false,
        }
    }

    /// What a contact on `surface` starts from: `None` leaves it to ordinary
    /// scrolling, `Some(None)` is a disabled control, where a swipe does
    /// nothing instead of reaching the surface behind it.
    fn pan_start(&mut self, surface: Surface, tx: &Tx) -> Option<Option<f32>> {
        if self.surface_blocked(surface) || self.gestures.pinch.is_some() {
            return None;
        }
        let playable = self.now.is_some() && !self.stream_hold();
        match surface {
            Surface::History
                if self.sidebar_overlay
                    || tx.text_focused()
                    || (self.back.is_empty() && self.fwd.is_empty()) =>
            {
                None
            }
            Surface::Sidebar if tx.text_focused() => None,
            Surface::History | Surface::Sidebar | Surface::Inspector => Some(Some(0.0)),
            Surface::Player => Some(playable.then_some(0.0)),
            Surface::Seek => {
                let enabled =
                    playable && self.progress.scrub.is_none() && self.progress.duration_ms() > 0.0;
                Some(enabled.then(|| {
                    self.catch_up_clock();
                    self.progress.fraction(self.clock)
                }))
            }
            Surface::Volume | Surface::VolumePopover => {
                Some((!self.bit_perfect_enabled()).then_some(self.volume))
            }
        }
    }

    fn pan(&mut self, surface: Surface, e: WheelEvent, tx: &mut Tx) -> bool {
        use GesturePhase::{Began, Ended};
        if !e.momentum {
            self.gestures.momentum_until = None;
        }
        if e.page || e.touch || !e.dx.is_finite() || !e.dy.is_finite() {
            return false;
        }
        let now = tx.clock();
        if e.momentum {
            // Swallow momentum from an active or just-finished swipe so it
            // never scrolls the newly arrived page or the page behind a panel.
            // Ordinary scrolling owns its scroll axis directly in Rune and
            // bypasses on_wheel during momentum.
            let tail = self.gestures.momentum_until.is_some_and(|u| now <= u);
            if !tail {
                self.gestures.momentum_until = None;
            }
            let swiping = self
                .gestures
                .pan
                .is_some_and(|p| p.stage != Stage::Scrolling);
            if swiping || tail {
                if e.phase == Ended {
                    self.gestures.momentum_until = None;
                } else if tail {
                    self.gestures.momentum_until = Some(now + MOMENTUM_WINDOW);
                }
                tx.live_only();
                return true;
            }
            return false;
        }

        // Redraw when the event undoes an earlier pull.
        let mut changed = false;
        if let Some(p) = self.gestures.pan {
            if e.phase == Began || e.cancelled || p.phased != e.precise {
                changed = self.spend_pan(tx);
                self.gestures.end_contact();
            } else if now >= p.deadline {
                changed = self.expire_pan(now, tx);
            } else if e.notch || ((e.dx != 0.0 || e.dy != 0.0) && !from_touchpad(&e)) {
                // A wheel used mid-contact must scroll without completing the swipe.
                changed = self.spend_pan(tx);
                self.gestures.end_contact();
                return self.leave_to_scrolling(changed, tx);
            } else if e.mods != Mods::NONE || p.surface != surface || !self.pan_valid(p) {
                changed = self.spend_pan(tx);
            }
        }
        if e.cancelled {
            return changed;
        }

        if self.gestures.pan.is_none() {
            let moved = e.dx != 0.0 || e.dy != 0.0;
            // A quick flick on Wayland can be a single `Ended` that moved. No
            // other precise contact starts without `Began`: a wheel can send
            // precise deltas too, but it never touches down.
            let starts = from_touchpad(&e)
                && e.mods == Mods::NONE
                && if e.precise {
                    e.phase == Began || (e.phase == Ended && moved)
                } else {
                    moved
                };
            if !starts {
                return self.leave_to_scrolling(changed, tx);
            }
            let start = self.pan_start(surface, tx);
            self.gestures.pan = Some(Pan {
                surface,
                stage: if start.is_some() {
                    Stage::Opening
                } else {
                    Stage::Scrolling
                },
                vertical: false,
                phased: e.precise,
                travel: (0.0, 0.0),
                distance: 0.0,
                initial: start.flatten(),
                epoch: self.gesture_epoch(surface),
                mini: self.mini.active,
                deadline: now,
            });
        }

        let mut p = self.gestures.pan.unwrap();
        let delay = p.touch(now);
        let held_y = p.travel.1;
        p.travel.0 += e.dx;
        p.travel.1 += e.dy;
        match p.stage {
            Stage::Opening => {
                let (x, y) = p.travel;
                let sideways = x.abs() > y.abs() * AXIS_BIAS;
                let either_axis = p.surface == Surface::VolumePopover;
                if !sideways && !either_axis && (x != 0.0 || y != 0.0) {
                    p.stage = Stage::Scrolling;
                    self.gestures.pan = Some(p);
                    if e.phase == Ended {
                        self.gestures.end_contact();
                    }
                    // Yield vertical scrolling without losing any opening dy
                    // held during horizontal-leaning touchdown wobble.
                    if held_y != 0.0
                        && let Some(vp) = self.scroll_viewport_for(surface)
                    {
                        let mut combined = e;
                        combined.dx = 0.0;
                        combined.dy += held_y;
                        tx.forward_wheel_with(vp, rune::WheelForward::new().event(combined));
                    } else {
                        tx.release_wheel_owner();
                    }
                    return changed;
                }
                p.vertical = y.abs() > x.abs();
                let along = if p.vertical { -y } else { x };
                if along.abs() >= SLOP {
                    p.distance = along - SLOP.copysign(along);
                    p.stage = if p.initial.is_some() {
                        Stage::Tracking
                    } else {
                        Stage::Spent
                    };
                }
            }
            Stage::Tracking => p.distance += if p.vertical { -e.dy } else { e.dx },
            Stage::Spent | Stage::Scrolling => {}
        }
        self.gestures.pan = Some(p);
        if p.stage == Stage::Tracking {
            let from = p.initial.unwrap_or_default();
            match surface {
                // Preview continuously, but issue only one backend seek on lift.
                Surface::Seek => self.progress.preview(from + p.distance / SEEK_SPAN),
                Surface::Volume | Surface::VolumePopover => {
                    self.preview_volume(from + p.distance / VOLUME_SPAN);
                }
                _ => {}
            }
        }
        if e.phase == Ended {
            if matches!(p.stage, Stage::Tracking | Stage::Spent) {
                self.gestures.momentum_until = Some(now + MOMENTUM_WINDOW);
            }
            changed |= self.finish_pan(true, tx);
            self.gestures.end_contact();
        } else if p.undecided_or_tracking() {
            tx.wake_after(Duration::from_secs_f64(delay));
        }
        if p.stage == Stage::Scrolling {
            return self.leave_to_scrolling(changed, tx);
        }
        if !changed {
            if p.stage == Stage::Tracking && surface != Surface::Seek {
                tx.instant();
            } else {
                tx.live_only();
            }
        }
        true
    }

    /// Lets Rune scroll with the event, even if a surface held the contact.
    fn leave_to_scrolling(&self, changed: bool, tx: &mut Tx) -> bool {
        if changed {
            tx.release_wheel_owner();
        }
        changed
    }

    /// Puts the surface back. The rest of the contact does nothing.
    fn spend_pan(&mut self, tx: &mut Tx) -> bool {
        let changed = self.finish_pan(false, tx);
        if let Some(p) = &mut self.gestures.pan
            && p.undecided_or_tracking()
        {
            p.stage = Stage::Spent;
        }
        changed
    }

    /// The contact went quiet. Only one that reports no lift may commit.
    fn expire_pan(&mut self, now: f64, tx: &mut Tx) -> bool {
        let Some(p) = self.gestures.pan else {
            return false;
        };
        if !p.phased && p.stage == Stage::Tracking {
            self.gestures.momentum_until = Some(now + MOMENTUM_WINDOW);
        }
        let changed = self.finish_pan(!p.phased, tx);
        self.gestures.end_contact();
        changed
    }

    /// Commits or undoes what the surface shows. Leaves the contact in place.
    fn finish_pan(&mut self, commit: bool, tx: &mut Tx) -> bool {
        let Some(p) = self.gestures.pan.filter(|p| p.stage == Stage::Tracking) else {
            return false;
        };
        let commit = commit && self.pan_valid(p);
        let right = p.travel.0 > 0.0;
        tx.animated();
        match p.surface {
            Surface::Seek => {
                if self.play_seq == p.epoch
                    && let Some(f) = self.progress.scrub
                {
                    self.catch_up_clock();
                    self.progress.cancel_preview(self.clock);
                    if commit && p.distance.abs() > 0.5 {
                        self.seek_ms(f as f64 * self.progress.duration_ms());
                    }
                }
            }
            Surface::Volume | Surface::VolumePopover => {
                let initial = p.initial.unwrap_or(self.volume);
                if commit {
                    self.set_volume(self.volume);
                    self.save_soon();
                } else if self.bit_perfect_enabled() {
                    self.volume = initial.clamp(0.0, 1.0);
                    self.choose_volume();
                } else {
                    self.preview_volume(initial);
                }
            }
            _ if !commit
                || p.travel.0.abs() < SWIPE
                || self.swipe_leads_nowhere(p.surface, right) => {}
            Surface::History => {
                if right {
                    self.go_back()
                } else {
                    self.go_forward()
                }
            }
            Surface::Player => {
                if right {
                    self.previous_track()
                } else {
                    self.next()
                }
            }
            Surface::Inspector => {
                let next = match (self.open_panel(), right) {
                    (Panel::Lyrics, false) => Panel::Queue,
                    (Panel::Queue, true) => Panel::Lyrics,
                    (Panel::Lyrics, true) => Panel::None,
                    _ => return true,
                };
                if self.mini.active {
                    self.toggle_mini_panel(next, tx);
                } else if next == Panel::Lyrics {
                    self.toggle_lyrics(tx);
                } else {
                    self.panel = next;
                }
            }
            Surface::Sidebar => {
                if self.sidebar_overlay {
                    self.sidebar_overlay = false;
                } else {
                    self.sidebar_open = false;
                    self.save_soon();
                }
            }
        }
        true
    }

    /// Two stops on each side of the default. Reflow at each 20% scale
    /// interval, retaining the keyed records instead of scaling their text.
    pub fn magnify_grid(&mut self, e: MagnifyEvent, tx: &mut Tx) -> bool {
        let panning = self.gestures.pan.is_some_and(|p| p.undecided_or_tracking());
        if self.gestures_blocked() || !e.delta.is_finite() || panning {
            return self.finish_pinch(false, tx);
        }
        if e.cancelled {
            return self.finish_pinch(false, tx);
        }
        let mut changed = false;
        if e.phase == GesturePhase::Began {
            changed |= self.finish_pinch(false, tx);
        }
        let phased = e.phase == GesturePhase::Began && !e.wheel;
        let p = self.gestures.pinch.get_or_insert(Pinch {
            initial: self.library_sort.grid_zoom.clamp(-2, 2),
            scale: 1.0,
            phased,
            epoch: self.nav_seq,
            deadline: 0.0,
        });
        let delay = if p.phased { LOST_CONTACT } else { BURST };
        p.deadline = tx.clock() + delay;
        p.scale = (p.scale * (1.0 + e.delta)).clamp(0.4, 2.5);
        let steps = (p.scale.ln() / 1.2_f32.ln()).round() as i8;
        let zoom = (p.initial + steps).clamp(-2, 2);
        if self.library_sort.grid_zoom != zoom {
            self.library_sort.grid_zoom = zoom;
            if !p.phased {
                self.save_soon();
            }
            tx.animated();
            changed = true;
        }
        if e.phase == GesturePhase::Ended {
            changed |= self.finish_pinch(true, tx);
        } else {
            tx.wake_after(Duration::from_secs_f64(delay));
        }
        if !changed {
            tx.live_only();
        }
        true
    }

    fn finish_pinch(&mut self, commit: bool, tx: &mut Tx) -> bool {
        let Some(p) = self.gestures.pinch.take() else {
            return false;
        };
        if self.library_sort.grid_zoom != p.initial {
            if commit || !p.phased {
                self.save_soon();
                return false;
            }
            self.library_sort.grid_zoom = p.initial;
            tx.animated();
            return true;
        }
        false
    }

    pub fn cancel_gestures(&mut self, tx: &mut Tx) {
        self.gestures.momentum_until = None;
        self.spend_pan(tx);
        self.finish_pinch(false, tx);
    }

    pub fn tick_gestures(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        if let Some(p) = self.gestures.pan {
            if p.undecided_or_tracking() && !self.pan_valid(p) {
                changed |= self.spend_pan(tx);
            } else if now >= p.deadline {
                changed |= self.expire_pan(now, tx);
            } else if p.undecided_or_tracking() {
                tx.wake_after(Duration::from_secs_f64(p.deadline - now));
            }
        }
        if let Some(p) = self.gestures.pinch {
            let valid = self.nav_seq == p.epoch && !self.gestures_blocked();
            if !valid || now >= p.deadline {
                changed |= self.finish_pinch(valid && !p.phased, tx);
            } else {
                tx.wake_after(Duration::from_secs_f64(p.deadline - now));
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use crate::queue::Start;

    #[test]
    fn seek_pan_catches_up_clock_before_preview_and_cancel() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.play_album("album-0", Start::Track(1));
        app.progress.sync(20_000.0, 200_000.0, true, app.clock);
        // Switch to live wall-clock mode and pretend 10 s passed without a tick.
        app.sync = false;
        app.clock_at = std::time::Instant::now() - Duration::from_secs(10);

        let mut tx = Tx::default();
        assert!(
            app.pan(
                Surface::Seek,
                WheelEvent::new(0.0, 0.0)
                    .precise(true)
                    .phase(GesturePhase::Began),
                &mut tx,
            )
        );
        let p = app.gestures.pan.expect("active seek pan");
        assert!(
            p.initial.is_some_and(|f| f > 0.14 && f < 0.18),
            "initial fraction should reflect ~30 s after catch-up, got {:?}",
            p.initial
        );

        assert!(
            app.pan(
                Surface::Seek,
                WheelEvent::new(mm(20.0), 0.0)
                    .precise(true)
                    .phase(GesturePhase::Moved),
                &mut tx,
            )
        );
        assert!(app.progress.scrub.is_some());

        // Another 5 s elapse before cancel; cancel must restore the caught-up playhead (~35 s).
        app.clock_at = std::time::Instant::now() - Duration::from_secs(5);
        assert!(
            app.pan(
                Surface::Seek,
                WheelEvent::new(0.0, 0.0)
                    .precise(true)
                    .phase(GesturePhase::Ended)
                    .cancelled(true),
                &mut tx,
            )
        );
        assert!(app.progress.scrub.is_none());
        let restored = app.progress.bar().get();
        assert!(
            restored > 0.165 && restored < 0.21,
            "cancel should snap bar to ~35 s caught-up playhead, got {restored}"
        );
    }

    #[test]
    fn popover_volume_follows_either_axis_and_only_while_it_is_open() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.set_volume(0.5);
        let mut tx = Tx::default();
        let mut contact = |app: &mut Lyra, dx: f32, dy: f32| {
            for (phase, d) in [
                (GesturePhase::Began, 0.5),
                (GesturePhase::Moved, 0.5),
                (GesturePhase::Ended, 0.0),
            ] {
                let e = WheelEvent::new(dx * d, dy * d).precise(true).phase(phase);
                app.pan(Surface::VolumePopover, e, &mut tx);
            }
        };
        let step = SLOP + 0.2 * VOLUME_SPAN;
        contact(&mut app, 0.0, -step);
        assert_eq!(app.volume, 0.5, "the popover is closed");
        app.output_picker_open = true;
        contact(&mut app, 0.0, -step);
        assert!((app.volume - 0.7).abs() < 0.01, "{}", app.volume);
        contact(&mut app, -step, 0.0);
        assert!((app.volume - 0.5).abs() < 0.01, "{}", app.volume);
        contact(&mut app, 0.0, -mm(1.0));
        assert!((app.volume - 0.5).abs() < 0.01, "{}", app.volume);
    }

    #[test]
    fn a_swipe_on_the_volume_is_kept_from_the_player_while_bit_perfect() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.play_album("album-0", Start::Track(1));
        app.bit_perfect = true;
        let (volume, song) = (app.volume, app.play_seq);
        let mut tx = Tx::default();
        for (phase, dx) in [
            (GesturePhase::Began, -mm(1.0)),
            (GesturePhase::Moved, -mm(24.0)),
            (GesturePhase::Ended, 0.0),
        ] {
            let e = WheelEvent::new(dx, 0.0).precise(true).phase(phase);
            assert!(app.pan(Surface::Volume, e, &mut tx), "{phase:?}");
        }
        assert_eq!((app.volume, app.play_seq), (volume, song));
        // A vertical scroll still goes to the page.
        let e = WheelEvent::new(0.0, -9.0)
            .precise(true)
            .phase(GesturePhase::Began);
        assert!(!app.pan(Surface::Volume, e, &mut tx));
    }

    #[test]
    fn unphased_wheel_pinch_saves_immediately_and_survives_cancel_or_navigation() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.sync = false;
        app.prefs_save_at = None;

        let mut tx = Tx::default();
        assert!(app.magnify_grid(MagnifyEvent::new(0.2).wheel(true).ticks(Some(1.0)), &mut tx));
        assert_eq!(app.library_sort.grid_zoom, 1);
        assert!(
            app.prefs_save_at.is_some(),
            "discrete Ctrl+Wheel zoom must schedule persistence immediately"
        );

        // Navigating away or blurring within BURST must never revert the wheel zoom.
        app.nav_seq = app.nav_seq.wrapping_add(1);
        assert!(!app.tick_gestures(0.02, &mut tx));
        assert_eq!(app.library_sort.grid_zoom, 1);

        assert!(app.magnify_grid(MagnifyEvent::new(0.2).wheel(true).ticks(Some(1.0)), &mut tx));
        assert_eq!(app.library_sort.grid_zoom, 2);
        app.cancel_gestures(&mut tx);
        assert_eq!(app.library_sort.grid_zoom, 2);
    }
}
