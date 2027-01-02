//! Live parametric equalizer response graph.
//!
//! Draws the 20 Hz–20 kHz response on a log frequency axis with a fixed ±24 dB gain range
//! inside a ±30 dB view, including the active preamp and sample-rate-dependent filter shapes.
//! Every filter gets a numbered, focusable handle: dragging moves frequency and gain, the wheel
//! adjusts Q, and selecting an overlapped handle cycles through the stack.

use lyra_core::{
    EQ_PARAM_FREQ_MAX, EQ_PARAM_FREQ_MIN, EQ_PARAM_GAIN_MAX_DB, EQ_PARAM_MAX_FILTERS,
    EQ_PARAM_Q_MAX, EQ_PARAM_Q_MIN, ParamFilter, ParamFilterKind,
};
use rune::tok::TextStyle;
use rune::{Align, Color, Cursor, Drag, El, LineCap, Phase, Shape, Tx, canvas, el, memo};

use crate::app::Lyra;
use crate::theme::{self, Theme, color_bits};
use crate::ui::kit;

/// Vertical half-range of the plot. Filter gains stop at ±24 dB, leaving room for the handle.
const VIEW_DB: f32 = 30.0;
/// Hit target around each handle, in points.
const HANDLE_HIT: f32 = 24.0;
/// Centres closer than this are treated as one overlapping handle cluster.
const HANDLE_OVERLAP: f32 = 18.0;
const LABEL_H: f32 = 13.0;
const CURVE_SAMPLE_MIN: usize = 96;
const CURVE_SAMPLE_MAX: usize = 240;

const DB_GRID: [f32; 5] = [24.0, 12.0, 0.0, -12.0, -24.0];
const GRID_MAJOR_HZ: [f32; 5] = [20.0, 100.0, 1_000.0, 10_000.0, 20_000.0];
const GRID_MINOR_HZ: [f32; 5] = [50.0, 200.0, 500.0, 2_000.0, 5_000.0];
const FREQ_TICKS: [(f32, &str); 10] = [
    (20.0, "20"),
    (50.0, "50"),
    (100.0, "100"),
    (200.0, "200"),
    (500.0, "500"),
    (1_000.0, "1k"),
    (2_000.0, "2k"),
    (5_000.0, "5k"),
    (10_000.0, "10k"),
    (20_000.0, "20k"),
];
/// Label candidates in importance order: decade marks first, then intermediate marks.
const FREQ_LABEL_PRIORITY: [usize; 8] = [5, 2, 8, 3, 6, 4, 7, 1];

const HANDLE_NUM: TextStyle = TextStyle::new(9.0, 650.0).features("'tnum' 1");

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GraphLayout {
    width: f32,
    height: f32,
    plot: Rect,
}

impl GraphLayout {
    fn new(width: f32) -> Self {
        let width = if width.is_finite() {
            width.max(1.0)
        } else {
            320.0
        };
        let narrow = width < 240.0;
        let left = if width < 90.0 {
            20.0
        } else if narrow {
            27.0
        } else {
            34.0
        };
        let right = 12.0;
        let top = if narrow { 8.0 } else { 10.0 };
        let bottom = if narrow { 20.0 } else { 22.0 };
        let height = (width * 0.46).clamp(156.0, 232.0);
        let plot_w = (width - left - right).max(8.0);
        let plot_h = (height - top - bottom).max(24.0);
        Self {
            width,
            height,
            plot: Rect {
                x: left,
                y: top,
                w: plot_w,
                h: plot_h,
            },
        }
    }
}

fn freq_to_x(layout: &GraphLayout, frequency: f32) -> f32 {
    let plot = layout.plot;
    let frequency = if frequency.is_finite() {
        frequency.clamp(EQ_PARAM_FREQ_MIN, EQ_PARAM_FREQ_MAX)
    } else {
        EQ_PARAM_FREQ_MIN
    };
    let span = (EQ_PARAM_FREQ_MAX / EQ_PARAM_FREQ_MIN).log10();
    let fraction = ((frequency / EQ_PARAM_FREQ_MIN).log10() / span).clamp(0.0, 1.0);
    plot.x + fraction * plot.w
}

fn x_to_freq(layout: &GraphLayout, x: f32) -> f32 {
    let plot = layout.plot;
    let fraction = if x.is_finite() {
        ((x - plot.x) / plot.w.max(1e-3)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    EQ_PARAM_FREQ_MIN * (EQ_PARAM_FREQ_MAX / EQ_PARAM_FREQ_MIN).powf(fraction)
}

fn db_to_y(layout: &GraphLayout, db: f32) -> f32 {
    let plot = layout.plot;
    let db = if db.is_finite() {
        db.clamp(-VIEW_DB, VIEW_DB)
    } else {
        0.0
    };
    plot.y + (VIEW_DB - db) / (2.0 * VIEW_DB) * plot.h
}

fn y_to_db(layout: &GraphLayout, y: f32) -> f32 {
    let plot = layout.plot;
    let fraction = if y.is_finite() {
        ((y - plot.y) / plot.h.max(1e-3)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    VIEW_DB - fraction * 2.0 * VIEW_DB
}

fn snap_frequency(frequency: f32) -> f32 {
    if frequency.is_finite() {
        frequency
            .round()
            .clamp(EQ_PARAM_FREQ_MIN, EQ_PARAM_FREQ_MAX)
    } else {
        EQ_PARAM_FREQ_MIN
    }
}

fn snap_gain(gain: f32) -> f32 {
    let snapped = if gain.is_finite() {
        (gain.clamp(-EQ_PARAM_GAIN_MAX_DB, EQ_PARAM_GAIN_MAX_DB) * 10.0).round() / 10.0
    } else {
        0.0
    };
    if snapped == 0.0 { 0.0 } else { snapped }
}

fn step_frequency(frequency: f32, delta: i32) -> f32 {
    let next = if frequency.is_finite() {
        frequency * 1.05_f32.powi(delta)
    } else {
        1_000.0
    };
    snap_frequency(next)
}

/// Handle gain used for placement: gainless filters stay on the 0 dB line.
fn handle_gain(filter: &ParamFilter) -> f32 {
    if filter.kind.has_gain() {
        filter.gain
    } else {
        0.0
    }
}

fn handle_center(layout: &GraphLayout, filter: &ParamFilter) -> [f32; 2] {
    [
        freq_to_x(layout, filter.frequency),
        db_to_y(layout, handle_gain(filter)),
    ]
}

fn handle_box(layout: &GraphLayout, filter: &ParamFilter) -> [f32; 4] {
    let center = handle_center(layout, filter);
    let max_x = (layout.width - HANDLE_HIT).max(0.0);
    let max_y = (layout.height - HANDLE_HIT).max(0.0);
    [
        (center[0] - HANDLE_HIT * 0.5).clamp(0.0, max_x),
        (center[1] - HANDLE_HIT * 0.5).clamp(0.0, max_y),
        HANDLE_HIT,
        HANDLE_HIT,
    ]
}

fn overlap_candidates(
    layout: &GraphLayout,
    filters: &[ParamFilter],
    center: [f32; 2],
) -> Vec<usize> {
    filters
        .iter()
        .enumerate()
        .filter_map(|(index, filter)| {
            let point = handle_center(layout, filter);
            let dx = point[0] - center[0];
            let dy = point[1] - center[1];
            (dx * dx + dy * dy <= HANDLE_OVERLAP * HANDLE_OVERLAP).then_some(index)
        })
        .collect()
}

fn next_overlap_index(
    layout: &GraphLayout,
    filters: &[ParamFilter],
    current: usize,
    center: [f32; 2],
) -> Option<usize> {
    let mut cluster = overlap_candidates(layout, filters, center);
    cluster.sort_unstable();
    if cluster.len() < 2 {
        return None;
    }
    let position = cluster
        .iter()
        .position(|&index| index == current)
        .unwrap_or(0);
    Some(cluster[(position + 1) % cluster.len()])
}

fn hit_handle(
    layout: &GraphLayout,
    filters: &[ParamFilter],
    selected: usize,
    x: f32,
    y: f32,
) -> Option<usize> {
    let half = HANDLE_HIT * 0.5;
    let mut best: Option<(usize, f32)> = None;
    for (index, filter) in filters.iter().enumerate() {
        let point = handle_center(layout, filter);
        let dx = (x - point[0]).abs();
        let dy = (y - point[1]).abs();
        if dx > half || dy > half {
            continue;
        }
        if index == selected {
            return Some(index);
        }
        let distance = dx * dx + dy * dy;
        if best.is_none_or(|(best_index, best_distance)| {
            distance < best_distance || (distance == best_distance && index > best_index)
        }) {
            best = Some((index, distance));
        }
    }
    best.map(|(index, _)| index)
}

fn visible_frequency_ticks(layout: &GraphLayout) -> Vec<usize> {
    let min_gap = if layout.plot.w < 180.0 { 30.0 } else { 40.0 };
    let mut chosen = vec![0usize, FREQ_TICKS.len() - 1];
    for &index in &FREQ_LABEL_PRIORITY {
        let x = freq_to_x(layout, FREQ_TICKS[index].0);
        let clear = chosen
            .iter()
            .all(|&kept| (freq_to_x(layout, FREQ_TICKS[kept].0) - x).abs() >= min_gap);
        if clear {
            chosen.push(index);
        }
    }
    chosen.sort_unstable();
    chosen
}

fn q_from_wheel(q: f32, dy: f32, precise: bool, touch: bool) -> f32 {
    if !q.is_finite() || !dy.is_finite() || dy == 0.0 {
        return q;
    }
    let unit = if touch {
        48.0
    } else if precise {
        960.0
    } else {
        120.0
    };
    let steps = (-dy / unit).clamp(-4.0, 4.0);
    let factor = 1.2_f64.powf(f64::from(steps)) as f32;
    (q * factor).clamp(EQ_PARAM_Q_MIN, EQ_PARAM_Q_MAX)
}

fn kind_label(kind: ParamFilterKind) -> &'static str {
    match kind {
        ParamFilterKind::Peak => tr!("sound.eq_kind_peak"),
        ParamFilterKind::LowShelf => tr!("sound.eq_kind_low_shelf"),
        ParamFilterKind::HighShelf => tr!("sound.eq_kind_high_shelf"),
        ParamFilterKind::LowPass => tr!("sound.eq_kind_low_pass"),
        ParamFilterKind::HighPass => tr!("sound.eq_kind_high_pass"),
        ParamFilterKind::Notch => tr!("sound.eq_kind_notch"),
    }
}

fn format_frequency(frequency: f32) -> String {
    if frequency >= 1_000.0 {
        format!("{:.2} kHz", frequency / 1_000.0)
    } else {
        format!("{:.0} Hz", frequency)
    }
}

fn format_db_signed(db: f32) -> String {
    let rounded = (db * 10.0).round() / 10.0;
    if rounded.abs() < 0.05 {
        "0.0 dB".into()
    } else if rounded > 0.0 {
        format!("+{rounded:.1} dB")
    } else {
        format!("{rounded:.1} dB")
    }
}

fn format_db_tick(db: f32) -> String {
    let rounded = db.round();
    if rounded > 0.0 {
        format!("+{rounded:.0}")
    } else {
        format!("{rounded:.0}")
    }
}

fn handle_description(index: usize, filter: &ParamFilter) -> String {
    let mut label = format!(
        "{} · {} · {}",
        tr!("sound.eq_filter_n", n = index + 1),
        kind_label(filter.kind),
        format_frequency(filter.frequency)
    );
    if filter.kind.has_gain() {
        label.push_str(" · ");
        label.push_str(&format_db_signed(filter.gain));
    }
    label.push_str(&format!(" · Q {:.2}", filter.q));
    if !filter.enabled {
        label.push_str(" · ");
        label.push_str(tr!("label.off"));
    }
    label
}

fn build_grid_shape(layout: &GraphLayout, dark: bool) -> Shape {
    let plot = layout.plot;
    let panel = if dark {
        Color::BLACK.alpha(0.16)
    } else {
        Color::WHITE.alpha(0.55)
    };
    let grid = if dark {
        Color::WHITE.alpha(0.08)
    } else {
        Color::BLACK.alpha(0.075)
    };
    let minor = if dark {
        Color::WHITE.alpha(0.045)
    } else {
        Color::BLACK.alpha(0.04)
    };
    let zero = if dark {
        Color::WHITE.alpha(0.22)
    } else {
        Color::BLACK.alpha(0.20)
    };
    let mut shape = Shape::new().rect([plot.x, plot.y, plot.w, plot.h], panel);
    for db in DB_GRID {
        let y = db_to_y(layout, db);
        let (width, color) = if db == 0.0 { (1.25, zero) } else { (1.0, grid) };
        shape = shape.line(
            [plot.x, y],
            [plot.x + plot.w, y],
            width,
            LineCap::Butt,
            color,
        );
    }
    for frequency in GRID_MAJOR_HZ {
        let x = freq_to_x(layout, frequency);
        shape = shape.line([x, plot.y], [x, plot.y + plot.h], 1.0, LineCap::Butt, grid);
    }
    if plot.w >= 240.0 {
        for frequency in GRID_MINOR_HZ {
            let x = freq_to_x(layout, frequency);
            shape = shape.line([x, plot.y], [x, plot.y + plot.h], 1.0, LineCap::Butt, minor);
        }
    }
    shape
}

/// Splits the curve into polygons between the curve and the 0 dB line.
fn curve_fills(points: &[[f32; 2]], zero_y: f32) -> Vec<(bool, Vec<[f32; 2]>)> {
    let mut fills = Vec::new();
    let Some(&first) = points.first() else {
        return fills;
    };
    let mut vertices: Vec<([f32; 2], bool)> = Vec::with_capacity(points.len() * 2);
    vertices.push((first, first[1] <= zero_y));
    for pair in points.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let a_above = a[1] <= zero_y;
        let b_above = b[1] <= zero_y;
        let crosses = (a[1] < zero_y && b[1] > zero_y) || (a[1] > zero_y && b[1] < zero_y);
        if crosses {
            let delta = b[1] - a[1];
            let t = if delta.abs() > 1e-6 {
                (zero_y - a[1]) / delta
            } else {
                0.5
            };
            let crossing = [a[0] + (b[0] - a[0]) * t, zero_y];
            vertices.push((crossing, a_above));
            vertices.push((crossing, b_above));
        }
        vertices.push((b, b_above));
    }

    let mut runs: Vec<(bool, Vec<[f32; 2]>)> = Vec::new();
    for &(point, above) in &vertices {
        if let Some((run_above, run)) = runs.last_mut()
            && *run_above == above
        {
            run.push(point);
            continue;
        }
        let previous = runs.last().and_then(|(_, run)| run.last()).copied();
        let mut next_run = Vec::new();
        if let Some(previous) = previous
            && (previous[1] - zero_y).abs() < 1e-3
            && (previous[0] - point[0]).abs() > 1e-4
        {
            next_run.push(previous);
        }
        next_run.push(point);
        runs.push((above, next_run));
    }

    for (above, run) in runs {
        if run.len() < 2 {
            continue;
        }
        let first = *run.first().unwrap();
        let last = *run.last().unwrap();
        let starts_off = (first[1] - zero_y).abs() > 0.05;
        let ends_off = (last[1] - zero_y).abs() > 0.05;
        if run.iter().all(|p| (p[1] - zero_y).abs() <= 0.05) {
            continue;
        }
        let mut polygon = Vec::with_capacity(run.len() + 2);
        polygon.extend_from_slice(&run);
        if ends_off {
            polygon.push([last[0], zero_y]);
        }
        if starts_off {
            polygon.push([first[0], zero_y]);
        }
        if polygon.len() >= 3 {
            fills.push((above, polygon));
        }
    }
    fills
}

fn build_curve_shape(s: &Lyra, layout: &GraphLayout, t: Theme) -> Shape {
    let rate = s.active_sample_rate().unwrap_or(48_000);
    let preamp = s.equalizer_preamp_db();
    let samples =
        ((layout.plot.w * 0.75).round() as usize).clamp(CURVE_SAMPLE_MIN, CURVE_SAMPLE_MAX);
    let ratio = EQ_PARAM_FREQ_MAX / EQ_PARAM_FREQ_MIN;
    let mut frequencies = Vec::with_capacity(samples + s.equalizer.parametric.len());
    for index in 0..samples {
        let fraction = index as f32 / (samples - 1) as f32;
        frequencies.push(EQ_PARAM_FREQ_MIN * ratio.powf(fraction));
    }
    // A narrow peak or notch can sit between the regular logarithmic samples.
    frequencies.extend(
        s.equalizer
            .parametric
            .as_slice()
            .iter()
            .filter(|filter| filter.enabled)
            .map(|filter| filter.frequency),
    );
    frequencies.sort_unstable_by(f32::total_cmp);
    frequencies.dedup();
    let mut gains = vec![0.0_f32; frequencies.len()];
    lyra_core::parametric_response_db(&s.equalizer.parametric, rate, &frequencies, &mut gains);

    let mut points = Vec::with_capacity(frequencies.len());
    for (frequency, gain) in frequencies.iter().zip(gains.iter()) {
        let total = *gain + preamp;
        points.push([freq_to_x(layout, *frequency), db_to_y(layout, total)]);
    }

    let active = !s.equalizer.parametric.is_flat() || preamp.abs() > 0.01;
    let color = if active { t.accent } else { t.text3 };
    let zero_y = db_to_y(layout, 0.0);
    let mut shape = Shape::new();
    for (above, polygon) in curve_fills(&points, zero_y) {
        let fill = if above {
            t.accent.alpha(0.13)
        } else {
            t.text2.alpha(0.09)
        };
        shape = shape.fill(polygon, fill);
    }
    if points.len() >= 2 {
        shape = shape.stroke(points.clone(), 5.0, color.alpha(0.14));
        shape = shape.stroke(points, 2.0, color);
    }
    shape
}

type CurveVersion = (
    u32,
    u32,
    Option<u32>,
    Option<u32>,
    u32,
    [u32; EQ_PARAM_MAX_FILTERS * 5],
    [u32; 4],
    [u32; 4],
    [u32; 4],
    bool,
);

fn curve_version(s: &Lyra, layout: &GraphLayout, t: Theme) -> CurveVersion {
    // Hash inputs only. Computing automatic headroom scans the response at up to
    // four rates, so keep it inside the memoized shape builder.
    let rate = s.active_sample_rate();
    let manual_preamp = (!s.equalizer.auto_preamp).then_some(s.equalizer.preamp.to_bits());
    let filters = s.equalizer.parametric.as_slice();
    let mut params = [0u32; EQ_PARAM_MAX_FILTERS * 5];
    for (index, filter) in filters.iter().take(EQ_PARAM_MAX_FILTERS).enumerate() {
        let at = index * 5;
        params[at] = u32::from(filter.enabled);
        params[at + 1] = filter.kind as u32;
        params[at + 2] = filter.frequency.to_bits();
        params[at + 3] = filter.gain.to_bits();
        params[at + 4] = filter.q.to_bits();
    }
    (
        layout.width.to_bits(),
        layout.height.to_bits(),
        rate,
        manual_preamp,
        filters.len() as u32,
        params,
        color_bits(t.accent),
        color_bits(t.text2),
        color_bits(t.text3),
        t.dark,
    )
}

fn apply_drag_point(s: &mut Lyra, layout: &GraphLayout, index: usize, center: [f32; 2]) -> bool {
    let Some(filter) = s.equalizer.parametric.get(index).copied() else {
        return false;
    };
    let frequency = snap_frequency(x_to_freq(layout, center[0]));
    let gain = if filter.kind.has_gain() {
        snap_gain(y_to_db(layout, center[1]))
    } else {
        filter.gain
    };
    if (filter.frequency - frequency).abs() < 1e-3 && (filter.gain - gain).abs() < 1e-3 {
        return false;
    }
    s.preview_parametric_point(index, frequency, gain);
    true
}

fn handle_drag(s: &mut Lyra, layout: GraphLayout, index: usize, d: &mut Drag, tx: &mut Tx) {
    let Some(filter) = s.equalizer.parametric.get(index).copied() else {
        return;
    };
    match d.phase {
        Phase::Down => {
            let center = handle_center(&layout, &filter);
            let selected = s
                .eq_param_selected
                .min(s.equalizer.parametric.len().saturating_sub(1));
            let already_selected = selected == index;
            d.set_data_xy(center);
            d.set_data_rect([
                filter.frequency,
                filter.gain,
                0.0,
                if already_selected { 1.0 } else { 0.0 },
            ]);
            d.data = if s.equalizer.enabled { 0.0 } else { 1.0 };
            if !already_selected {
                s.eq_param_selected = index;
                tx.instant();
            }
        }
        Phase::Move => {
            let origin = d.data_xy();
            let mut data = d.data_rect();
            let travel = d.dx.abs().max(d.dy.abs());
            if data[2] < 0.5 && travel < 0.5 {
                return;
            }
            data[2] = 1.0;
            d.set_data_rect(data);
            let center = [origin[0] + d.dx, origin[1] + d.dy];
            if apply_drag_point(s, &layout, index, center) {
                tx.instant();
            }
        }
        Phase::Up => {
            let origin = d.data_xy();
            let data = d.data_rect();
            if d.cancelled() {
                if data[2] >= 0.5 {
                    // Restore the model without live-sending an enabled curve first. A drag
                    // that started disabled only needs one final disabled live update.
                    s.set_equalizer_filter_frequency_preview(index, data[0]);
                    s.set_equalizer_filter_gain_preview(index, data[1]);
                    if d.data >= 0.5 {
                        s.set_equalizer_enabled(false);
                    } else {
                        s.commit_equalizer_filter();
                    }
                    tx.instant();
                }
                return;
            }
            let travel = d.dx.abs().max(d.dy.abs());
            let moved = data[2] >= 0.5 || travel >= 0.5;
            if moved {
                let center = [origin[0] + d.dx, origin[1] + d.dy];
                let _ = apply_drag_point(s, &layout, index, center);
                s.commit_equalizer_filter();
                tx.instant();
            } else if data[3] >= 0.5 {
                let center = handle_center(&layout, &filter);
                if let Some(next) =
                    next_overlap_index(&layout, s.equalizer.parametric.as_slice(), index, center)
                {
                    s.eq_param_selected = next;
                    tx.instant();
                }
            }
        }
    }
}

fn wheel_adjust(s: &mut Lyra, layout: &GraphLayout, e: rune::WheelEvent, tx: &mut Tx) -> bool {
    let len = s.equalizer.parametric.len();
    if len == 0 || !e.dy.is_finite() || e.dy == 0.0 {
        return false;
    }
    let selected = s.eq_param_selected.min(len - 1);
    let Some(target) = hit_handle(
        layout,
        s.equalizer.parametric.as_slice(),
        selected,
        e.x,
        e.y,
    ) else {
        return false;
    };
    let Some(current_q) = s.equalizer.parametric.get(target).map(|filter| filter.q) else {
        return false;
    };
    let next_q = q_from_wheel(current_q, e.dy, e.precise, e.touch);
    if next_q != current_q {
        s.set_equalizer_filter_q_preview(target, next_q);
        s.commit_equalizer_filter();
        tx.instant();
    } else if selected != target {
        s.eq_param_selected = target;
        tx.instant();
    }
    true
}

fn handle_el(
    layout: &GraphLayout,
    index: usize,
    filter: &ParamFilter,
    selected: bool,
    t: Theme,
) -> El {
    let rect = handle_box(layout, filter);
    let (fill, border, text_color, border_w) = match (filter.enabled, selected) {
        (true, true) => (
            t.accent,
            if t.dark {
                Color::WHITE.alpha(0.92)
            } else {
                Color::WHITE
            },
            Color::WHITE,
            1.5,
        ),
        (true, false) => (t.accent.alpha(0.92), t.bg.alpha(0.8), Color::WHITE, 1.0),
        (false, true) => (t.surface, t.accent, t.accent_text, 1.5),
        (false, false) => (t.surface, t.text3, t.text3, 1.0),
    };
    let diameter = if selected { 20.0 } else { 17.0 };
    let offset = (HANDLE_HIT - diameter) * 0.5;
    let mut dot = el()
        .key("handle-dot")
        .absolute(offset, offset)
        .size(diameter, diameter)
        .radius(diameter * 0.5)
        .fill(fill)
        .border(border_w, border)
        .center()
        .child(kit::label((index + 1).to_string(), HANDLE_NUM, text_color))
        .a11y_hidden();
    if selected {
        dot = dot.shadow(0.5, 2.0, t.shadow_soft);
    }
    let layout_copy = *layout;
    el().key(format!("eq-param-handle-{index}"))
        .absolute(rect[0], rect[1])
        .size(HANDLE_HIT, HANDLE_HIT)
        .radius(HANDLE_HIT * 0.5)
        .instant_changes()
        .paint_order(if selected { 2 } else { 1 })
        .role("slider")
        .label(handle_description(index, filter))
        .range_value(
            f64::from(filter.frequency),
            f64::from(EQ_PARAM_FREQ_MIN),
            f64::from(EQ_PARAM_FREQ_MAX),
        )
        .focusable(true)
        .cursor(Cursor::Pointer)
        .on_step(move |s: &mut Lyra, delta: i32, _tx: &mut Tx| {
            let Some(current) = s.equalizer.parametric.get(index).copied() else {
                return;
            };
            let frequency = step_frequency(current.frequency, delta);
            s.preview_parametric_point(index, frequency, current.gain);
            s.commit_equalizer_filter();
        })
        .on_step_limit(move |s: &mut Lyra, max_end: bool, _tx: &mut Tx| {
            let Some(current) = s.equalizer.parametric.get(index).copied() else {
                return;
            };
            let frequency = if max_end {
                EQ_PARAM_FREQ_MAX
            } else {
                EQ_PARAM_FREQ_MIN
            };
            s.preview_parametric_point(index, frequency, current.gain);
            s.commit_equalizer_filter();
        })
        .on_drag(move |s: &mut Lyra, d: &mut Drag, tx: &mut Tx| {
            handle_drag(s, layout_copy, index, d, tx);
        })
        .child(dot)
}

/// Builds the live parametric response graph, `width` points wide.
pub(super) fn graph(s: &Lyra, width: f32, t: Theme) -> El {
    let layout = GraphLayout::new(width);
    let filters = s.equalizer.parametric.as_slice();
    let selected = if filters.is_empty() {
        0
    } else {
        s.eq_param_selected.min(filters.len().saturating_sub(1))
    };

    let grid_version = (layout.width.to_bits(), layout.height.to_bits(), t.dark);
    let grid = memo("eq-param-graph-grid", grid_version, || {
        let shape = build_grid_shape(&layout, t.dark);
        canvas(shape)
            .absolute(0.0, 0.0)
            .size(layout.width, layout.height)
            .a11y_hidden()
    });
    let curve_ver = curve_version(s, &layout, t);
    let curve = memo("eq-param-graph-curve", curve_ver, || {
        let shape = build_curve_shape(s, &layout, t);
        canvas(shape)
            .absolute(0.0, 0.0)
            .size(layout.width, layout.height)
            .a11y_hidden()
    });

    let mut graph = el()
        .key("eq-param-graph")
        .w(layout.width)
        .h(layout.height)
        .radius(12.0)
        .fill(if t.dark {
            Color::WHITE.alpha(0.04)
        } else {
            Color::BLACK.alpha(0.035)
        })
        .border(t.hair, t.sep_subtle)
        .role("group")
        .label(format!(
            "{} · {}",
            tr!("sound.equalizer"),
            tr!("sound.eq_mode_parametric")
        ))
        .on_wheel(move |s: &mut Lyra, e: rune::WheelEvent, tx: &mut Tx| {
            wheel_adjust(s, &layout, e, tx)
        })
        .child(grid)
        .child(curve);

    let tick_label_w = (layout.plot.x - 6.0).max(10.0);
    let unit_label_w = (layout.plot.x - 10.0).max(10.0);
    graph = graph.child(
        kit::label("dB", theme::NUM_TINY, t.text3)
            .absolute(0.0, 1.5)
            .w(unit_label_w)
            .h(11.0)
            .align(Align::End)
            .a11y_hidden(),
    );
    for db in DB_GRID {
        let y = db_to_y(&layout, db);
        let y = (y - LABEL_H * 0.5).clamp(0.0, (layout.height - LABEL_H).max(0.0));
        let color = if db == 0.0 { t.text2 } else { t.text3 };
        graph = graph.child(
            kit::label(format_db_tick(db), theme::NUM_TINY, color)
                .absolute(0.0, y)
                .w(tick_label_w)
                .h(LABEL_H)
                .align(Align::End)
                .align_y(Align::Center)
                .a11y_hidden(),
        );
    }
    let label_y = layout.plot.y + layout.plot.h + 3.0;
    for index in visible_frequency_ticks(&layout) {
        let (frequency, text) = FREQ_TICKS[index];
        let center_x = freq_to_x(&layout, frequency);
        let label_w = if text.len() <= 2 { 20.0 } else { 26.0 };
        let x = (center_x - label_w * 0.5).clamp(0.0, (layout.width - label_w).max(0.0));
        graph = graph.child(
            kit::label(text, theme::NUM_TINY, t.text3)
                .absolute(x, label_y)
                .w(label_w)
                .h(LABEL_H)
                .align(Align::Center)
                .align_y(Align::Center)
                .a11y_hidden(),
        );
    }
    graph = graph.child(
        kit::label("Hz", theme::NUM_TINY, t.text3)
            .absolute(0.0, label_y)
            .w(unit_label_w)
            .h(LABEL_H)
            .align(Align::End)
            .align_y(Align::Center)
            .a11y_hidden(),
    );

    for (index, filter) in filters.iter().enumerate() {
        graph = graph.child(handle_el(&layout, index, filter, index == selected, t));
    }
    graph
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_core::EqualizerMode;
    use rune::{Cx, Env, Runtime};

    use crate::app::Saved;
    use crate::backend::Backend;
    use crate::theme::Accent;

    const TEST_WIDTH: f32 = 420.0;

    fn test_theme() -> Theme {
        Theme::resolve(true, 1.0, Accent::Red)
    }

    fn test_view(s: &Lyra, _cx: &mut Cx<Lyra>) -> El {
        let t = test_theme();
        el().size(480.0, 300.0)
            .padding(16.0)
            .child(graph(s, TEST_WIDTH, t))
    }

    fn app_with_filters(filters: &[ParamFilter]) -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.set_equalizer_mode(EqualizerMode::Parametric);
        for &filter in filters {
            let _ = app.equalizer.parametric.push(filter);
        }
        app.equalizer.enabled = true;
        app.eq_param_selected = 0;
        app.commit_equalizer();
        app
    }

    fn handle_center_in_window(rt: &Runtime<Lyra>, index: usize) -> (f32, f32) {
        let rect = rt
            .presented(&format!("eq-param-handle-{index}"))
            .unwrap_or_else(|| panic!("missing eq-param-handle-{index}"))
            .0;
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn click_at(rt: &mut Runtime<Lyra>, x: f32, y: f32) {
        rt.pointer_down(x, y);
        rt.frame(0.02);
        rt.pointer_up(x, y);
        rt.frame(0.06);
    }

    #[test]
    fn log_db_mapping_ticks_and_edge_handles_are_responsive() {
        for width in [120.0_f32, 184.0, 320.0, 556.0] {
            let layout = GraphLayout::new(width);
            assert_eq!(layout.width, width);
            let left = layout.plot.x;
            let right = layout.plot.x + layout.plot.w;
            assert!((freq_to_x(&layout, EQ_PARAM_FREQ_MIN) - left).abs() < 0.01);
            assert!((freq_to_x(&layout, EQ_PARAM_FREQ_MAX) - right).abs() < 0.01);
            let midpoint = x_to_freq(&layout, left + layout.plot.w * 0.5);
            let expected_midpoint =
                EQ_PARAM_FREQ_MIN * (EQ_PARAM_FREQ_MAX / EQ_PARAM_FREQ_MIN).sqrt();
            assert!(
                (midpoint - expected_midpoint).abs() < 1.0,
                "{width}: log midpoint {midpoint} != {expected_midpoint}"
            );
            for frequency in [20.0_f32, 50.0, 100.0, 440.0, 1_000.0, 5_000.0, 20_000.0] {
                let round_trip = x_to_freq(&layout, freq_to_x(&layout, frequency));
                assert!(
                    (round_trip - frequency).abs() <= frequency * 0.002 + 1.0,
                    "{width}: {frequency} Hz round-tripped to {round_trip}"
                );
            }
            assert!((x_to_freq(&layout, left - 100.0) - EQ_PARAM_FREQ_MIN).abs() < 0.01);
            assert!((x_to_freq(&layout, right + 100.0) - EQ_PARAM_FREQ_MAX).abs() < 0.5);
            assert!(db_to_y(&layout, 24.0) < db_to_y(&layout, 0.0));
            assert!(db_to_y(&layout, 0.0) < db_to_y(&layout, -24.0));
            assert!((y_to_db(&layout, db_to_y(&layout, 12.0)) - 12.0).abs() < 0.01);
            assert!((y_to_db(&layout, db_to_y(&layout, -24.0)) + 24.0).abs() < 0.01);
            assert_eq!(y_to_db(&layout, layout.plot.y - 100.0), VIEW_DB);
            assert_eq!(
                y_to_db(&layout, layout.plot.y + layout.plot.h + 100.0),
                -VIEW_DB
            );

            let ticks = visible_frequency_ticks(&layout);
            assert!(ticks.contains(&0usize) && ticks.contains(&9usize));
            for pair in ticks.windows(2) {
                let gap = freq_to_x(&layout, FREQ_TICKS[pair[1]].0)
                    - freq_to_x(&layout, FREQ_TICKS[pair[0]].0);
                assert!(gap >= 29.9, "{width}: frequency labels only {gap} pt apart");
            }

            for filter in [
                ParamFilter {
                    frequency: EQ_PARAM_FREQ_MIN,
                    gain: EQ_PARAM_GAIN_MAX_DB,
                    ..ParamFilter::default()
                },
                ParamFilter {
                    frequency: EQ_PARAM_FREQ_MAX,
                    gain: -EQ_PARAM_GAIN_MAX_DB,
                    ..ParamFilter::default()
                },
                ParamFilter {
                    frequency: EQ_PARAM_FREQ_MIN,
                    gain: -EQ_PARAM_GAIN_MAX_DB,
                    ..ParamFilter::default()
                },
                ParamFilter {
                    frequency: EQ_PARAM_FREQ_MAX,
                    gain: EQ_PARAM_GAIN_MAX_DB,
                    ..ParamFilter::default()
                },
            ] {
                let rect = handle_box(&layout, &filter);
                assert!(rect[0] >= 0.0 && rect[1] >= 0.0);
                assert!(rect[0] + rect[2] <= layout.width + 0.001);
                assert!(rect[1] + rect[3] <= layout.height + 0.001);
            }
            let gainless = ParamFilter {
                kind: ParamFilterKind::LowPass,
                frequency: 1_000.0,
                gain: 18.0,
                ..ParamFilter::default()
            };
            assert!((handle_center(&layout, &gainless)[1] - db_to_y(&layout, 0.0)).abs() < 0.01);
        }
    }

    #[test]
    fn wheel_q_scaling_is_toward_the_scroll_direction_and_clamps() {
        let up = q_from_wheel(1.0, -120.0, false, false);
        let down = q_from_wheel(1.0, 120.0, false, false);
        assert!(up > 1.0 && down < 1.0);
        assert!((up - 1.2).abs() < 0.011, "notch Q {up}");
        assert!((q_from_wheel(1.0, -120.0, true, false) - 1.0).abs() < 0.06);
        assert!((q_from_wheel(20.0, -120.0, false, false) - EQ_PARAM_Q_MAX).abs() < 1e-4);
        assert!((q_from_wheel(0.1, 120.0, false, false) - EQ_PARAM_Q_MIN).abs() < 1e-4);
        assert_eq!(q_from_wheel(1.0, 0.0, false, false), 1.0);
        assert_eq!(step_frequency(1_000.0, 0), 1_000.0);
        assert!(step_frequency(1_000.0, 1) > 1_000.0);
        assert_eq!(step_frequency(EQ_PARAM_FREQ_MAX, 5), EQ_PARAM_FREQ_MAX);
    }

    #[test]
    fn graph_drag_wheel_gainless_and_disabled_interactions() {
        let app = app_with_filters(&[ParamFilter {
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: 6.0,
            q: 1.0,
            ..ParamFilter::default()
        }]);
        let mut rt = Runtime::new(app, test_view, (480.0, 300.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);
        let graph_rect = rt.presented("eq-param-graph").expect("graph").0;
        let layout = GraphLayout::new(TEST_WIDTH);
        let (start_x, start_y) = handle_center_in_window(&rt, 0);
        let expected = handle_center(&layout, rt.state.equalizer.parametric.get(0).unwrap());
        assert!((start_x - (graph_rect[0] + expected[0])).abs() < 0.75);
        assert!((start_y - (graph_rect[1] + expected[1])).abs() < 0.75);

        let target = (
            graph_rect[0] + freq_to_x(&layout, 2_000.0),
            graph_rect[1] + db_to_y(&layout, -6.0),
        );
        rt.pointer_down(start_x, start_y);
        rt.pointer_move(target.0, target.1);
        rt.frame(0.016);
        rt.pointer_up(target.0, target.1);
        rt.frame(0.08);
        let filter = *rt.state.equalizer.parametric.get(0).unwrap();
        assert!(
            (filter.frequency - 2_000.0).abs() <= 25.0,
            "drag frequency {}",
            filter.frequency
        );
        assert!(
            (filter.gain + 6.0).abs() <= 0.35,
            "drag gain {}",
            filter.gain
        );
        assert_eq!(rt.state.eq_param_selected, 0);
        assert!(rt.state.equalizer.enabled);

        let q0 = filter.q;
        let (handle_x, handle_y) = handle_center_in_window(&rt, 0);
        rt.wheel_event(rune::WheelEvent::new(0.0, -120.0).at(handle_x, handle_y));
        rt.frame(0.05);
        let q1 = rt.state.equalizer.parametric.get(0).unwrap().q;
        assert!(q1 > q0, "wheel up should raise Q: {q0} -> {q1}");
        rt.wheel_event(rune::WheelEvent::new(0.0, 120.0).at(handle_x, handle_y));
        rt.frame(0.05);
        let q2 = rt.state.equalizer.parametric.get(0).unwrap().q;
        assert!(q2 < q1, "wheel down should lower Q: {q1} -> {q2}");
        let empty_x = graph_rect[0] + layout.plot.x + layout.plot.w * 0.2;
        let empty_y = graph_rect[1] + layout.plot.y + layout.plot.h * 0.25;
        rt.wheel_event(rune::WheelEvent::new(0.0, -120.0).at(empty_x, empty_y));
        rt.frame(0.05);
        let q3 = rt.state.equalizer.parametric.get(0).unwrap().q;
        assert!(
            (q3 - q2).abs() < 1e-4,
            "wheel off a handle should leave Q for modal scrolling"
        );

        let (handle_x, handle_y) = handle_center_in_window(&rt, 0);
        let far = (graph_rect[0] + layout.width + 40.0, graph_rect[1] - 8.0);
        rt.pointer_down(handle_x, handle_y);
        rt.pointer_move(far.0, far.1);
        rt.frame(0.016);
        rt.pointer_up(far.0, far.1);
        rt.frame(0.08);
        let filter = *rt.state.equalizer.parametric.get(0).unwrap();
        assert!(
            (filter.frequency - EQ_PARAM_FREQ_MAX).abs() < 1.0,
            "edge frequency {}",
            filter.frequency
        );
        assert!(
            (filter.gain - EQ_PARAM_GAIN_MAX_DB).abs() < 0.01,
            "edge gain {}",
            filter.gain
        );
        let gain_before_gainless = filter.gain;

        rt.update(|s, _| s.set_equalizer_filter_kind(0, ParamFilterKind::LowPass));
        rt.frame(0.08);
        let (handle_x, handle_y) = handle_center_in_window(&rt, 0);
        let zero_y = graph_rect[1] + db_to_y(&layout, 0.0);
        assert!(
            (handle_y - zero_y).abs() < 0.75,
            "gainless handle should sit on 0 dB: {handle_y} vs {zero_y}"
        );
        let target = (graph_rect[0] + freq_to_x(&layout, 500.0), handle_y + 60.0);
        rt.pointer_down(handle_x, handle_y);
        rt.pointer_move(target.0, target.1);
        rt.frame(0.016);
        rt.pointer_up(target.0, target.1);
        rt.frame(0.08);
        let filter = *rt.state.equalizer.parametric.get(0).unwrap();
        assert!(
            (filter.frequency - 500.0).abs() <= 15.0,
            "gainless drag frequency {}",
            filter.frequency
        );
        assert!(
            (filter.gain - gain_before_gainless).abs() < 0.01,
            "gainless drag changed gain: {}",
            filter.gain
        );

        rt.update(|s, _| {
            if let Some(first) = s.equalizer.parametric.get_mut(0) {
                first.enabled = false;
            }
            let _ = s.equalizer.parametric.push(ParamFilter {
                frequency: 1_000.0,
                gain: 0.0,
                q: 1.0,
                ..ParamFilter::default()
            });
            s.eq_param_selected = 1;
            s.commit_equalizer();
        });
        rt.frame(0.12);
        let (disabled_x, disabled_y) = handle_center_in_window(&rt, 0);
        click_at(&mut rt, disabled_x, disabled_y);
        assert_eq!(rt.state.eq_param_selected, 0);
        assert!(!rt.state.equalizer.parametric.get(0).unwrap().enabled);
        assert_eq!(rt.state.equalizer.parametric.len(), 2);
    }

    #[test]
    fn overlapping_handles_cycle_on_click() {
        let app = app_with_filters(&[
            ParamFilter::default(),
            ParamFilter::default(),
            ParamFilter::default(),
        ]);
        let mut rt = Runtime::new(app, test_view, (480.0, 300.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);
        let (x, y) = handle_center_in_window(&rt, 0);
        click_at(&mut rt, x, y);
        assert_eq!(rt.state.eq_param_selected, 1);
        click_at(&mut rt, x, y);
        assert_eq!(rt.state.eq_param_selected, 2);
        click_at(&mut rt, x, y);
        assert_eq!(rt.state.eq_param_selected, 0);
    }

    #[test]
    fn curve_fills_shades_peaking_filter_with_near_zero_endpoints() {
        let layout = GraphLayout::new(TEST_WIDTH);
        let filter = ParamFilter {
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: 6.0,
            q: 1.41,
            ..ParamFilter::default()
        };
        let mut curve = lyra_core::ParamEq::default();
        assert!(curve.push(filter));
        let mut frequencies = Vec::with_capacity(CURVE_SAMPLE_MAX);
        for index in 0..CURVE_SAMPLE_MAX {
            let fraction = index as f32 / (CURVE_SAMPLE_MAX - 1) as f32;
            frequencies
                .push(EQ_PARAM_FREQ_MIN * (EQ_PARAM_FREQ_MAX / EQ_PARAM_FREQ_MIN).powf(fraction));
        }
        frequencies.push(filter.frequency);
        frequencies.sort_unstable_by(f32::total_cmp);
        frequencies.dedup();
        let mut gains = vec![0.0_f32; frequencies.len()];
        lyra_core::parametric_response_db(&curve, 48_000, &frequencies, &mut gains);
        let points: Vec<[f32; 2]> = frequencies
            .iter()
            .zip(gains.iter())
            .map(|(frequency, gain)| [freq_to_x(&layout, *frequency), db_to_y(&layout, *gain)])
            .collect();
        let zero_y = db_to_y(&layout, 0.0);
        let fills = curve_fills(&points, zero_y);
        assert!(
            fills
                .iter()
                .any(|(above, polygon)| *above && polygon.len() >= 3),
            "peaking filter with near-zero endpoints should shade its boost lobe"
        );
        let peak_y = db_to_y(&layout, 6.0);
        assert!(
            fills
                .iter()
                .any(|(above, polygon)| *above && polygon.iter().any(|p| p[1] <= peak_y + 2.0)),
            "boost fill should reach near the +6 dB peak"
        );
    }

    #[test]
    fn curve_fills_shades_interior_lobes_between_zero_crossings() {
        let zero_y = 100.0;
        let points = [
            [0.0, zero_y],
            [10.0, zero_y - 30.0],
            [20.0, zero_y + 20.0],
            [30.0, zero_y - 30.0],
            [40.0, zero_y],
        ];
        let fills = curve_fills(&points, zero_y);
        assert_eq!(
            fills.iter().filter(|(above, _)| *above).count(),
            2,
            "two boost lobes should get fills"
        );
        assert_eq!(
            fills.iter().filter(|(above, _)| !*above).count(),
            1,
            "the interior cut lobe should get a fill"
        );
        assert!(
            fills.iter().all(|(_, polygon)| polygon.len() >= 3),
            "every shaded lobe needs a closed polygon"
        );
    }

    #[test]
    fn drag_cancel_preserves_disabled_equalizer() {
        let mut app = app_with_filters(&[ParamFilter {
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: 6.0,
            q: 1.0,
            ..ParamFilter::default()
        }]);
        app.equalizer.enabled = false;
        let mut rt = Runtime::new(app, test_view, (480.0, 300.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);
        assert!(!rt.state.equalizer.enabled);

        let graph_rect = rt.presented("eq-param-graph").expect("graph").0;
        let layout = GraphLayout::new(TEST_WIDTH);
        let (start_x, start_y) = handle_center_in_window(&rt, 0);
        let target = (
            graph_rect[0] + freq_to_x(&layout, 2_000.0),
            graph_rect[1] + db_to_y(&layout, -6.0),
        );
        rt.pointer_down(start_x, start_y);
        rt.pointer_move(target.0, target.1);
        rt.frame(0.016);
        assert!(
            rt.state.equalizer.enabled,
            "dragging previews the curve with the EQ enabled"
        );

        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::NONE,
        });
        rt.frame(0.08);
        rt.frame(0.08);
        assert!(
            !rt.state.equalizer.enabled,
            "cancelling a drag should restore the EQ's disabled state"
        );
        let filter = *rt.state.equalizer.parametric.get(0).unwrap();
        assert!((filter.frequency - 1_000.0).abs() < 1e-3);
        assert!((filter.gain - 6.0).abs() < 1e-3);
    }
}
