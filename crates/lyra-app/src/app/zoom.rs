//! Global interface zoom: applies Rune's page zoom (80%–200%) and keeps windows usable.

use rune::Tx;

use super::Lyra;
use crate::ui::mini::MiniStyle;

pub(crate) const MIN_ZOOM_PERCENT: u16 = 80;
pub(crate) const MAX_ZOOM_PERCENT: u16 = 200;
pub(crate) const DEFAULT_ZOOM_PERCENT: u16 = 100;
const ZOOM_STEP_PERCENT: u16 = 10;

/// The smallest view area Lyra keeps usable when a window is resized at high zoom.
const MIN_USABLE_VIEW: (f32, f32) = (420.0, 360.0);
const NORMAL_MIN_WINDOW: (f32, f32) = (560.0, 520.0);

pub(crate) fn clamp_zoom_percent(percent: u16) -> u16 {
    percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT)
}

pub(crate) fn zoom_scale(percent: u16) -> f32 {
    f32::from(clamp_zoom_percent(percent)) / 100.0
}

pub(crate) fn scaled_size((width, height): (f32, f32), zoom_percent: u16) -> (f32, f32) {
    let scale = zoom_scale(zoom_percent);
    (width * scale, height * scale)
}

/// The OS window minimum in logical window points. Normal windows keep the historical
/// minimum at 100% and grow enough that the view never becomes narrower than a compact
/// usable layout; MiniPlayer windows scale with their content so their view stays designed.
pub(crate) fn window_min_size(mini: Option<MiniStyle>, zoom_percent: u16) -> (f32, f32) {
    let scale = zoom_scale(zoom_percent);
    match mini {
        Some(style) => scaled_size(style.min_size(), zoom_percent),
        None => (
            NORMAL_MIN_WINDOW.0.max(MIN_USABLE_VIEW.0 * scale),
            NORMAL_MIN_WINDOW.1.max(MIN_USABLE_VIEW.1 * scale),
        ),
    }
}

impl Lyra {
    /// The current interface zoom factor, 1.0 at 100%.
    pub fn zoom_scale(&self) -> f32 {
        zoom_scale(self.zoom_percent)
    }

    /// Minimum window content size for the current zoom and compact mode.
    pub fn window_min_size(&self) -> (f32, f32) {
        window_min_size(
            self.mini.active.then_some(self.mini.style),
            self.zoom_percent,
        )
    }

    /// Sets interface zoom to `percent`, clamped to 80%–200%, persists it, and keeps the
    /// window limits and compact window size in step with the new view scale.
    pub fn set_zoom_percent(&mut self, percent: u16, tx: &mut Tx) {
        let percent = clamp_zoom_percent(percent);
        if self.zoom_percent == percent {
            return;
        }
        self.zoom_percent = percent;
        self.lyrics_prep.set(true);
        self.dirty = true;
        self.apply_zoom_window_limits(tx);
        self.save_soon();
    }

    pub fn zoom_in(&mut self, tx: &mut Tx) {
        self.step_zoom(1, tx);
    }

    pub fn zoom_out(&mut self, tx: &mut Tx) {
        self.step_zoom(-1, tx);
    }

    pub fn reset_zoom(&mut self, tx: &mut Tx) {
        self.set_zoom_percent(DEFAULT_ZOOM_PERCENT, tx);
    }

    fn step_zoom(&mut self, direction: i16, tx: &mut Tx) {
        let next =
            i32::from(self.zoom_percent) + i32::from(direction) * i32::from(ZOOM_STEP_PERCENT);
        self.set_zoom_percent(
            next.clamp(i32::from(MIN_ZOOM_PERCENT), i32::from(MAX_ZOOM_PERCENT)) as u16,
            tx,
        );
    }

    fn apply_zoom_window_limits(&self, tx: &mut Tx) {
        let min = self.window_min_size();
        tx.set_window_size_limits(Some(min), None);
        if self.mini.active {
            tx.resize_window(scaled_size(self.mini.target_size(), self.zoom_percent));
            return;
        }
        let Some(current) = self
            .window_handle
            .as_ref()
            .and_then(|handle| handle.placement())
            .filter(|p| !p.maximized && !p.minimized && !p.full_screen)
            .map(|p| {
                let scale = p.scale.max(1.0) as f32;
                (
                    p.content_size.0 as f32 / scale,
                    p.content_size.1 as f32 / scale,
                )
            })
        else {
            return;
        };
        if current.0 + 0.5 < min.0 || current.1 + 0.5 < min.1 {
            tx.resize_window_instant((current.0.max(min.0), current.1.max(min.1)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_percent_is_clamped_to_the_supported_range() {
        assert_eq!(clamp_zoom_percent(0), 80);
        assert_eq!(clamp_zoom_percent(79), 80);
        assert_eq!(clamp_zoom_percent(80), 80);
        assert_eq!(clamp_zoom_percent(100), 100);
        assert_eq!(clamp_zoom_percent(200), 200);
        assert_eq!(clamp_zoom_percent(201), 200);
        assert_eq!(zoom_scale(80), 0.8);
        assert_eq!(zoom_scale(200), 2.0);
        assert_eq!(DEFAULT_ZOOM_PERCENT, 100);
    }

    #[test]
    fn minimum_window_sizes_keep_a_usable_view_at_every_zoom() {
        for percent in [80, 100, 125, 150, 200] {
            let scale = zoom_scale(percent);
            let (w, h) = window_min_size(None, percent);
            assert!(w >= 560.0 && h >= 520.0, "{percent}%: {w}x{h}");
            assert!(
                w / scale >= 420.0 - 0.01 && h / scale >= 360.0 - 0.01,
                "{percent}%: view {}x{}",
                w / scale,
                h / scale
            );
            for style in [MiniStyle::Square, MiniStyle::Strip] {
                let (mw, mh) = window_min_size(Some(style), percent);
                let (bw, bh) = style.min_size();
                assert!((mw - bw * scale).abs() < 0.01, "{percent}% {style:?}");
                assert!((mh - bh * scale).abs() < 0.01, "{percent}% {style:?}");
            }
        }
        assert_eq!(window_min_size(None, 100), (560.0, 520.0));
    }
}
