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

/// The zoomed minimum capped to the logical work area of the display the window is on.
/// Zoom itself stays at the user's full percentage; only the minimum window size is capped
/// so a small or scaled display (for example a logical 1280×680 work area at 200% zoom) can
/// still fit the window and keep its controls reachable.
pub(crate) fn window_min_size_in_work_area(
    mini: Option<MiniStyle>,
    zoom_percent: u16,
    work_area: Option<(f32, f32)>,
) -> (f32, f32) {
    let requested = window_min_size(mini, zoom_percent);
    match work_area {
        Some((width, height))
            if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 =>
        {
            (requested.0.min(width), requested.1.min(height))
        }
        _ => requested,
    }
}

fn valid_work_area(work_area: Option<(f32, f32)>) -> Option<(f32, f32)> {
    work_area.filter(|(width, height)| {
        width.is_finite() && height.is_finite() && *width > 0.0 && *height > 0.0
    })
}

/// Fits `size` to at least `min` and, when known, no larger than the display work area.
pub(crate) fn size_within_work_area(
    size: (f32, f32),
    min: (f32, f32),
    work_area: Option<(f32, f32)>,
) -> (f32, f32) {
    let max = valid_work_area(work_area).unwrap_or((f32::INFINITY, f32::INFINITY));
    (size.0.max(min.0).min(max.0), size.1.max(min.1).min(max.1))
}

/// Logical content size of a normal placement, using its own display scale.
pub(crate) fn placement_logical_content_size(
    placement: &rune::WindowPlacement,
) -> Option<(f32, f32)> {
    let scale = if placement.scale.is_finite() && placement.scale > 0.0 {
        placement.scale as f32
    } else {
        1.0
    };
    let (width, height) = (
        placement.content_size.0 as f32 / scale,
        placement.content_size.1 as f32 / scale,
    );
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0)
        .then_some((width, height))
}

/// Logical work area of the primary display as a fallback for hosts that do not yet report a
/// placement work area when the window handle first arrives. `Display::work_area` is in the
/// display's physical desktop pixels, while the app's window sizes are logical points.
pub(crate) fn primary_display_work_area() -> Option<(f32, f32)> {
    let displays = rune::displays();
    let display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())?;
    let ((_, _), (width, height)) = display.work_area();
    let scale = if display.scale.is_finite() && display.scale > 0.0 {
        display.scale as f32
    } else {
        1.0
    };
    valid_work_area(Some((width as f32 / scale, height as f32 / scale)))
}

impl Lyra {
    /// The current interface zoom factor, 1.0 at 100%.
    pub fn zoom_scale(&self) -> f32 {
        zoom_scale(self.zoom_percent)
    }

    /// Minimum window content size for the current zoom, compact mode and display work area.
    pub fn window_min_size(&self) -> (f32, f32) {
        window_min_size_in_work_area(
            self.mini.active.then_some(self.mini.style),
            self.zoom_percent,
            self.window_work_area,
        )
    }

    /// Preferred MiniPlayer content size for the current panel/zoom, capped to the display work
    /// area so a compact window cannot open larger than the monitor it is on.
    pub(crate) fn mini_window_size(&self) -> (f32, f32) {
        size_within_work_area(
            scaled_size(self.mini.target_size(), self.zoom_percent),
            self.window_min_size(),
            self.window_work_area,
        )
    }

    /// Updates the logical work area of the current display and reapplies the zoom limits.
    /// Even when the area is unchanged, fitting still runs so an oversized window can be
    /// brought back inside the display after a placement report.
    #[cfg(test)]
    pub(crate) fn set_window_work_area(&mut self, work_area: Option<(f32, f32)>, tx: &mut Tx) {
        self.window_work_area = valid_work_area(work_area);
        self.apply_zoom_window_limits(tx);
    }

    /// Applies a native placement report: latches the display work area and fits the window
    /// from this placement's own size, whether or not the work area changed.
    pub(crate) fn apply_window_placement(
        &mut self,
        work_area: Option<(f32, f32)>,
        placement: &rune::WindowPlacement,
        tx: &mut Tx,
    ) {
        self.window_work_area = valid_work_area(work_area);
        let min = self.window_min_size();
        self.window_min_applied = Some(min);
        tx.set_window_size_limits(Some(min), None);
        if placement.maximized || placement.minimized || placement.full_screen {
            return;
        }
        let current = placement_logical_content_size(placement);
        if self.mini.active {
            let target = self.mini_window_size();
            if current.is_none_or(|current| {
                (target.0 - current.0).abs() > 0.5 || (target.1 - current.1).abs() > 0.5
            }) {
                tx.resize_window(target);
            }
            return;
        }
        let Some(current) = current else {
            return;
        };
        let target = size_within_work_area(current, min, self.window_work_area);
        if (target.0 - current.0).abs() > 0.5 || (target.1 - current.1).abs() > 0.5 {
            tx.resize_window_instant(target);
        }
    }

    /// Applies the zoom minimum/limits once the display work area is known. Cheap when nothing
    /// changed; called from the first poll after the window handle/placement arrives.
    pub(crate) fn sync_zoom_window_limits(&mut self, tx: &mut Tx) {
        let mut area_just_known = false;
        if self.window_work_area.is_none() && self.window_handle.is_some() {
            if let Some(area) = self
                .window_handle
                .as_ref()
                .and_then(|handle| handle.placement())
                .and_then(|placement| placement.logical_work_area())
                .and_then(|(_, size)| valid_work_area(Some(size)))
                .or_else(primary_display_work_area)
            {
                self.window_work_area = Some(area);
                area_just_known = true;
            }
            if self.window_work_area.is_none() {
                // Wait for the first placement/display report rather than briefly imposing an
                // uncapped minimum that may not fit the screen.
                return;
            }
        }
        let min = self.window_min_size();
        if area_just_known || self.window_min_applied != Some(min) {
            self.apply_zoom_window_limits(tx);
        }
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

    fn apply_zoom_window_limits(&mut self, tx: &mut Tx) {
        let min = self.window_min_size();
        self.window_min_applied = Some(min);
        tx.set_window_size_limits(Some(min), None);
        let current = self
            .window_handle
            .as_ref()
            .and_then(|handle| handle.placement())
            .filter(|p| !p.maximized && !p.minimized && !p.full_screen)
            .and_then(|p| placement_logical_content_size(&p));
        if self.mini.active {
            let target = self.mini_window_size();
            if current.is_none_or(|current| {
                (target.0 - current.0).abs() > 0.5 || (target.1 - current.1).abs() > 0.5
            }) {
                tx.resize_window(target);
            }
            return;
        }
        let Some(current) = current else {
            return;
        };
        let target = size_within_work_area(current, min, self.window_work_area);
        if (target.0 - current.0).abs() > 0.5 || (target.1 - current.1).abs() > 0.5 {
            tx.resize_window_instant(target);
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

    #[test]
    fn zoomed_minimum_fits_scaled_work_area_without_reducing_zoom() {
        // A 2x display with a 2560x1360 physical work area exposes 1280x680 logical points.
        let work_area = Some((1280.0, 680.0));
        assert_eq!(zoom_scale(200), 2.0);
        let (w, h) = window_min_size_in_work_area(None, 200, work_area);
        assert_eq!((w, h), (840.0, 680.0));
        assert!(w <= 1280.0 && h <= 680.0, "minimum must fit the work area");
        assert!(
            h / zoom_scale(200) >= 340.0,
            "capped height keeps a workable 420x340 view at 200%"
        );
        // Unknown or invalid work areas keep the requested minimum.
        assert_eq!(
            window_min_size_in_work_area(None, 200, None),
            (840.0, 720.0)
        );
        assert_eq!(
            window_min_size_in_work_area(None, 200, Some((0.0, 680.0))),
            (840.0, 720.0)
        );
        // MiniPlayer minima also cannot exceed the work area.
        for style in [MiniStyle::Square, MiniStyle::Strip] {
            let (w, h) = window_min_size_in_work_area(Some(style), 200, Some((480.0, 400.0)));
            assert!(w <= 480.0 && h <= 400.0, "{style:?}: {w}x{h}");
        }
    }
}
