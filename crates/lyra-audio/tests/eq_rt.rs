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
