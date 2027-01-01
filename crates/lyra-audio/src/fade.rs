//! Equal-power fade gains without a transcendental call on every sample.
//!
//! A fade's cos/sin pair follows a constant rotation, so each frame only needs a complex
//! multiply. Exact values are recomputed every few dozen frames to keep rounding from drifting.

/// Frames between exact trig resyncs.
const RESYNC_FRAMES: u8 = 64;

/// Equal-power gains over a possibly fractional interval of frames.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CosSinRamp {
    start: f64,
    end: f64,
    step: f64,
    cos_step: f64,
    sin_step: f64,
    cos: f64,
    sin: f64,
    next_index: usize,
    until_resync: u8,
}

impl CosSinRamp {
    /// Sample each frame at its midpoint. `start` and `length` are in frames.
    pub(crate) fn new(start: f64, length: f64) -> Self {
        let step = std::f64::consts::FRAC_PI_2 / length;
        let (sin_step, cos_step) = step.sin_cos();
        Self {
            start,
            end: start + length,
            step,
            cos_step,
            sin_step,
            cos: 1.0,
            sin: 0.0,
            next_index: 0,
            until_resync: 0,
        }
    }

    #[inline(always)]
    pub(crate) fn next(&mut self) -> (f64, f64) {
        let frame = self.next_index as f64 + 0.5;
        self.next_index += 1;
        if frame <= self.start {
            return (1.0, 0.0);
        }
        if frame >= self.end {
            return (0.0, 1.0);
        }
        if self.until_resync == 0 {
            (self.sin, self.cos) = ((frame - self.start) * self.step).sin_cos();
            self.until_resync = RESYNC_FRAMES;
        } else {
            let cos = self.cos * self.cos_step - self.sin * self.sin_step;
            let sin = self.sin * self.cos_step + self.cos * self.sin_step;
            self.cos = cos;
            self.sin = sin;
        }
        self.until_resync -= 1;
        (self.cos, self.sin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramp_matches_trig_over_a_long_fade() {
        let frames = 192_000usize;
        let step = std::f64::consts::FRAC_PI_2 / frames as f64;
        let mut ramp = CosSinRamp::new(0.0, frames as f64);
        let mut max_error = 0.0f64;
        let mut max_unit_error = 0.0f64;
        for i in 0..frames {
            let (cos, sin) = ramp.next();
            let angle = (i as f64 + 0.5) * step;
            let (want_sin, want_cos) = angle.sin_cos();
            max_error = max_error
                .max((cos - want_cos).abs())
                .max((sin - want_sin).abs());
            max_unit_error = max_unit_error.max((cos * cos + sin * sin - 1.0).abs());
        }
        assert!(max_error < 1e-12, "max trig error {max_error}");
        assert!(
            max_unit_error < 1e-12,
            "max unit-circle error {max_unit_error}"
        );
    }

    #[test]
    fn delayed_ramp_clamps_before_and_after_the_blend() {
        let mut ramp = CosSinRamp::new(24.5, 50.0);
        for i in 0..100 {
            let (a, b) = ramp.next();
            let (x, y) = crate::equal_power_gains((i as f64 - 24.0) / 50.0);
            assert!((a - x).abs() < 1e-12 && (b - y).abs() < 1e-12);
        }
    }
}
