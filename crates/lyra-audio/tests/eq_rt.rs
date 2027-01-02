//! Parametric equalizer updates and processing must not allocate on the audio path.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use lyra_audio::{EqFilter, Equalizer};
use lyra_core::{EQ_PARAM_MAX_FILTERS, ParamEq, ParamFilter, ParamFilterKind};

thread_local! {
    static ALLOCS: Cell<Option<usize>> = const { Cell::new(None) };
}

fn note_alloc() {
    let _ = ALLOCS.try_with(|slot| {
        if let Some(count) = slot.get() {
            slot.set(Some(count + 1));
        }
    });
}

struct CountingAllocator;

// SAFETY: Every method forwards to the system allocator with unchanged arguments.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        note_alloc();
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn count_allocs<T>(run: impl FnOnce() -> T) -> (T, usize) {
    ALLOCS.with(|slot| slot.set(Some(0)));
    let out = run();
    let count = ALLOCS.with(|slot| slot.replace(None)).unwrap_or(0);
    (out, count)
}

#[test]
fn parametric_updates_and_rendering_do_not_allocate() {
    let mut curve = ParamEq::default();
    for index in 0..EQ_PARAM_MAX_FILTERS {
        assert!(curve.push(ParamFilter {
            enabled: true,
            kind: ParamFilterKind::ALL[index % ParamFilterKind::ALL.len()],
            frequency: 25.0 * 1_000.0_f32.powf(index as f32 / 23.0),
            gain: if index % 2 == 0 { 4.0 } else { -3.0 },
            q: 0.7 + (index % 4) as f32,
        }));
    }
    let initial = Equalizer {
        preamp_db: 0.0,
        auto_preamp: true,
        bands_db: [0.0; 10],
        parametric: curve,
    };
    let (mut filter, with_settings_allocs) =
        count_allocs(|| EqFilter::with_settings(48_000, Some(&initial)));
    assert_eq!(with_settings_allocs, 0);

    let mut source = vec![0i32; 2048 * 2];
    source.chunks_mut(2).enumerate().for_each(|(frame, slot)| {
        let sample = ((frame as f64 * 0.13).sin() * 400_000_000.0) as i32;
        slot[0] = sample;
        slot[1] = -sample;
    });

    let ((), update_allocs) = count_allocs(|| {
        let mut changed = curve;
        if let Some(filter) = changed.get_mut(0) {
            filter.frequency = 1_500.0;
            filter.gain = 6.0;
            filter.q = 2.0;
        }
        if let Some(filter) = changed.get_mut(1) {
            filter.enabled = false;
        }
        let next = Equalizer {
            preamp_db: -6.0,
            auto_preamp: false,
            bands_db: [0.0; 10],
            parametric: changed,
        };
        filter.set(Some(&next));
        filter.process_channels(&mut source, 2);
        filter.set(None);
        filter.process_channels(&mut source, 2);
    });
    assert_eq!(
        update_allocs, 0,
        "preparing/applying equalizer updates and rendering allocated"
    );
}

fn sparse_parametric_curve(peak_hz: f32, peak_db: f32) -> ParamEq {
    let mut curve = ParamEq::default();
    for slot in 0..16 {
        let filter = match slot {
            0 => ParamFilter {
                enabled: true,
                kind: ParamFilterKind::LowShelf,
                frequency: 120.0,
                gain: 3.5,
                q: 0.707,
            },
            6 => ParamFilter {
                enabled: true,
                kind: ParamFilterKind::Peak,
                frequency: peak_hz,
                gain: peak_db,
                q: 1.4,
            },
            13 => ParamFilter {
                enabled: true,
                kind: ParamFilterKind::HighShelf,
                frequency: 8_000.0,
                gain: -2.0,
                q: 0.707,
            },
            _ => ParamFilter {
                enabled: false,
                kind: ParamFilterKind::Peak,
                frequency: 400.0 + slot as f32 * 150.0,
                gain: 0.0,
                q: 1.0,
            },
        };
        assert!(curve.push(filter));
    }
    curve
}

fn rms_db_ch0(samples: &[i32], channels: usize) -> f64 {
    const FULL_SCALE: f64 = 2_147_483_648.0;
    let tail = &samples[samples.len() / 2..];
    let frames = tail.len() / channels;
    let sum: f64 = tail
        .chunks_exact(channels)
        .map(|frame| (f64::from(frame[0]) / FULL_SCALE).powi(2))
        .sum();
    10.0 * (sum / frames.max(1) as f64).max(1e-30).log10()
}

#[test]
fn rapid_drags_and_multichannel_steady_state_are_zero_alloc_and_chunk_invariant() {
    for (rate, channels) in [(44_100u32, 1usize), (48_000, 2), (96_000, 6), (192_000, 8)] {
        let frames = 1_024;
        let mut source = vec![0i32; frames * channels];
        for (frame, slot) in source.chunks_exact_mut(channels).enumerate() {
            let t = frame as f64 / f64::from(rate);
            for (ch, out) in slot.iter_mut().enumerate() {
                let s = ((std::f64::consts::TAU * (1_000.0 + ch as f64 * 125.0) * t).sin()
                    * 350_000_000.0) as i32;
                *out = s;
            }
        }

        let initial = Equalizer {
            preamp_db: 0.0,
            auto_preamp: true,
            bands_db: [0.0; 10],
            parametric: sparse_parametric_curve(1_000.0, 6.0),
        };
        let drag_targets: [Equalizer; 4] = [
            Equalizer {
                parametric: sparse_parametric_curve(1_250.0, 8.0),
                ..initial
            },
            Equalizer {
                parametric: sparse_parametric_curve(1_600.0, -5.0),
                ..initial
            },
            Equalizer {
                preamp_db: 0.0,
                auto_preamp: true,
                bands_db: [5.0, 3.0, 0.0, -2.0, 0.0, 4.0, 0.0, -1.0, 2.0, 3.0],
                parametric: ParamEq::default(),
            },
            Equalizer {
                preamp_db: -6.0,
                auto_preamp: false,
                bands_db: [0.0; 10],
                parametric: sparse_parametric_curve(2_000.0, 4.0),
            },
        ];

        // One-shot vs non-aligned chunk processing must be bit-for-bit identical and zero-alloc.
        let mut one_shot = source.clone();
        let mut chunked = source.clone();
        let mut drag_one = source.clone();
        let mut drag_chunk = source.clone();
        let drain_frames = rate as usize;
        let mut drain_one = vec![0i32; drain_frames * channels];
        let mut drain_chunk = vec![0i32; drain_frames * channels];
        let mut one_bypassed = false;
        let mut chunk_bypassed = false;
        let ((), allocs) = count_allocs(|| {
            let mut f_one = EqFilter::with_settings(rate, Some(&initial));
            let mut f_chunk = EqFilter::with_settings(rate, Some(&initial));
            f_one.process_channels(&mut one_shot, channels);

            let mut at = 0usize;
            for &step in &[1usize, 19, 63, 64, 65, 255, 557] {
                let end = (at + step).min(frames);
                f_chunk.process_channels(&mut chunked[at * channels..end * channels], channels);
                at = end;
            }
            assert_eq!(at, frames);

            // Rapid PEQ drag sequence with queued transitions: both filters receive the same
            // edits, while one processes each drag slice whole and the other splits it into
            // non-aligned chunks. Neither may allocate.
            for target in &drag_targets {
                f_one.set(Some(target));
                f_chunk.set(Some(target));
                f_one.process_channels(&mut drag_one[..256 * channels], channels);
                let mut at = 0usize;
                for &step in &[1usize, 19, 63, 64, 65, 44] {
                    let end = (at + step).min(256);
                    f_chunk
                        .process_channels(&mut drag_chunk[at * channels..end * channels], channels);
                    at = end;
                }
                assert_eq!(at, 256);
            }

            // Return to flat behind any queued fades, then process one full second of frames:
            // enough for every queued 50 ms crossfade and the preamp release at all rates.
            f_one.set(None);
            f_chunk.set(None);
            f_one.process_channels(&mut drain_one, channels);
            let drain_steps = [1usize, 19, 63, 64, 65, 255, 557, 1_024];
            let mut at = 0usize;
            let mut step_idx = 0usize;
            while at < drain_frames {
                let step = drain_steps[step_idx % drain_steps.len()];
                step_idx += 1;
                let end = (at + step).min(drain_frames);
                f_chunk.process_channels(&mut drain_chunk[at * channels..end * channels], channels);
                at = end;
            }
            assert_eq!(at, drain_frames);
            one_bypassed = f_one.is_bypassed();
            chunk_bypassed = f_chunk.is_bypassed();
        });
        assert_eq!(
            allocs, 0,
            "EqFilter allocated during steady-state or rapid drag ({rate} Hz, {channels} ch)"
        );
        assert_eq!(
            chunked, one_shot,
            "chunk-size invariance failed ({rate} Hz, {channels} ch)"
        );
        assert_eq!(
            drag_chunk, drag_one,
            "rapid-edit chunk-size invariance failed ({rate} Hz, {channels} ch)"
        );
        assert_eq!(
            drain_chunk, drain_one,
            "queued-fade chunk-size invariance failed ({rate} Hz, {channels} ch)"
        );
        assert!(
            one_bypassed && chunk_bypassed,
            "rapid-edit filter did not settle to bypass after queued fades ({rate} Hz, {channels} ch)"
        );
    }

    // Measurable before/after level check on a 1 kHz stereo tone (bypass vs +6 dB Peak vs auto).
    let rate = 48_000u32;
    let dry: Vec<i32> = (0..rate as usize / 2)
        .flat_map(|i| {
            let s = ((std::f64::consts::TAU * 1_000.0 * i as f64 / f64::from(rate)).sin()
                * 200_000_000.0) as i32;
            [s, s]
        })
        .collect();
    let dry_db = rms_db_ch0(&dry, 2);

    let mut peak = ParamEq::default();
    assert!(peak.push(ParamFilter {
        enabled: true,
        kind: ParamFilterKind::Peak,
        frequency: 1_000.0,
        gain: 6.0,
        q: 1.0,
    }));
    let manual_eq = Equalizer {
        preamp_db: 0.0,
        auto_preamp: false,
        bands_db: [0.0; 10],
        parametric: peak,
    };
    let auto_eq = Equalizer {
        auto_preamp: true,
        ..manual_eq
    };

    let mut bypassed = dry.clone();
    let mut manual_wet = dry.clone();
    let mut auto_wet = dry.clone();
    let ((), level_allocs) = count_allocs(|| {
        let mut f_bypass = EqFilter::with_settings(rate, None);
        assert!(f_bypass.is_bypassed());
        f_bypass.process(&mut bypassed);
        EqFilter::with_settings(rate, Some(&manual_eq)).process(&mut manual_wet);
        EqFilter::with_settings(rate, Some(&auto_eq)).process(&mut auto_wet);
    });
    assert_eq!(level_allocs, 0);
    assert_eq!(bypassed, dry);
    let manual_delta = rms_db_ch0(&manual_wet, 2) - dry_db;
    let auto_delta = rms_db_ch0(&auto_wet, 2) - dry_db;
    assert!(
        (manual_delta - 6.0).abs() < 0.2,
        "manual +6 dB peak delta was {manual_delta:+.2} dB"
    );
    assert!(
        auto_delta.abs() < 0.2,
        "auto-preamp +6 dB peak delta was {auto_delta:+.2} dB"
    );
}

/// Reproducible zero-allocation throughput measurement for real-time `EqFilter` paths.
///
/// Run with:
/// `cargo test --release -p lyra-audio --test eq_rt -- --ignored --nocapture`
#[test]
#[ignore = "release microbenchmark"]
fn bench_eq_rt_zero_alloc_throughput() {
    use std::hint::black_box;
    use std::time::Instant;

    fn measure(label: &str, iterations: usize, mut run: impl FnMut()) {
        run();
        let mut trials = [0.0f64; 5];
        for slot in &mut trials {
            let start = Instant::now();
            for _ in 0..iterations {
                run();
            }
            *slot = start.elapsed().as_secs_f64() * 1e6 / iterations as f64;
        }
        trials.sort_by(f64::total_cmp);
        let ((), allocs) = count_allocs(&mut run);
        assert_eq!(allocs, 0, "{label}: audio path allocated {allocs} times");
        println!("{label}: {:.2} us/block (0 allocs)", trials[2]);
    }

    let mut dense = ParamEq::default();
    for index in 0..EQ_PARAM_MAX_FILTERS {
        assert!(dense.push(ParamFilter {
            enabled: true,
            kind: ParamFilterKind::ALL[index % ParamFilterKind::ALL.len()],
            frequency: 25.0 * 1_000.0_f32.powf(index as f32 / 23.0),
            gain: if index % 2 == 0 { 4.0 } else { -3.0 },
            q: 0.7 + (index % 4) as f32,
        }));
    }

    let stereo_src: Vec<i32> = (0..1_024 * 2)
        .map(|i| ((i as f64 * 0.13).sin() * 400_000_000.0) as i32)
        .collect();
    let surround_src: Vec<i32> = (0..1_024 * 6)
        .map(|i| ((i as f64 * 0.07).sin() * 400_000_000.0) as i32)
        .collect();

    let sparse_eq = Equalizer {
        preamp_db: 0.0,
        auto_preamp: true,
        bands_db: [0.0; 10],
        parametric: sparse_parametric_curve(1_000.0, 6.0),
    };
    let dense_eq = Equalizer {
        preamp_db: 0.0,
        auto_preamp: true,
        bands_db: [0.0; 10],
        parametric: dense,
    };
    let graphic_eq = Equalizer {
        preamp_db: 0.0,
        auto_preamp: true,
        bands_db: [6.0, 4.0, 2.0, 0.0, -2.0, 3.0, 1.0, -1.0, 4.0, 5.0],
        parametric: ParamEq::default(),
    };

    let mut f_sparse = EqFilter::with_settings(48_000, Some(&sparse_eq));
    let mut buf = stereo_src.clone();
    measure(
        "eq_rt stereo 48k, 3 active sparse PEQ (1024f)",
        4_000,
        || {
            buf.copy_from_slice(&stereo_src);
            f_sparse.process(black_box(&mut buf));
            black_box(&buf);
        },
    );

    let mut f_dense = EqFilter::with_settings(192_000, Some(&dense_eq));
    measure("eq_rt stereo 192k, 24 active PEQ (1024f)", 1_500, || {
        buf.copy_from_slice(&stereo_src);
        f_dense.process(black_box(&mut buf));
        black_box(&buf);
    });

    let mut f_surround = EqFilter::with_settings(48_000, Some(&dense_eq));
    let mut sbuf = surround_src.clone();
    measure("eq_rt 5.1 48k, 24 active PEQ (1024f)", 800, || {
        sbuf.copy_from_slice(&surround_src);
        f_surround.process_channels(black_box(&mut sbuf), 6);
        black_box(&sbuf);
    });

    let mut f_graphic = EqFilter::with_settings(48_000, Some(&graphic_eq));
    measure(
        "eq_rt stereo 48k, 10-band graphic EQ (1024f)",
        3_000,
        || {
            buf.copy_from_slice(&stereo_src);
            f_graphic.process(black_box(&mut buf));
            black_box(&buf);
        },
    );

    let drag_a = Equalizer {
        preamp_db: -3.0,
        auto_preamp: false,
        bands_db: [0.0; 10],
        parametric: sparse_parametric_curve(1_000.0, 5.0),
    };
    let drag_b = Equalizer {
        preamp_db: -3.0,
        auto_preamp: false,
        bands_db: [0.0; 10],
        parametric: sparse_parametric_curve(1_800.0, -4.0),
    };
    let mut f_drag = EqFilter::with_settings(48_000, Some(&drag_a));
    let mut flip = false;
    measure(
        "eq_rt stereo 48k, rapid PEQ drag crossfade (512f)",
        2_000,
        || {
            buf[..512 * 2].copy_from_slice(&stereo_src[..512 * 2]);
            f_drag.set(Some(if flip { &drag_a } else { &drag_b }));
            flip = !flip;
            f_drag.process(black_box(&mut buf[..512 * 2]));
            black_box(&buf[..512 * 2]);
        },
    );
}
