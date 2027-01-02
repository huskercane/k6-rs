//! What a metrics snapshot allocates. This has its own test binary because it
//! replaces the global allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use k6_core::metrics::BuiltinMetrics;
use k6_core::traits::Timings;

struct CountingAllocator;

thread_local!(static ALLOCATED: Cell<usize> = const { Cell::new(0) });

// SAFETY: defers to the system allocator. Counting does not allocate.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATED.try_with(|bytes| bytes.set(bytes.get() + layout.size()));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn allocated_by<R>(run: impl FnOnce() -> R) -> usize {
    let before = ALLOCATED.get();
    std::hint::black_box(run());
    ALLOCATED.get() - before
}

fn with_tag_sets(count: usize) -> BuiltinMetrics {
    let metrics = BuiltinMetrics::with_series([], 100_000);
    for i in 0..count {
        let tags = [("url".to_string(), format!("http://x/{i}"))];
        let timings = Timings {
            duration: 5.0,
            ..Default::default()
        };
        metrics.record_http_request_tagged(&timings, false, &tags);
    }
    metrics
}

/// Thresholds take a snapshot periodically while VUs record samples.
#[test]
fn a_snapshot_does_not_copy_tagged_series() {
    let [few, many] = [1, 1000].map(|tag_sets| {
        let metrics = with_tag_sets(tag_sets);
        allocated_by(|| metrics.registry.snapshot(1.0))
    });
    assert!(many < few * 2, "{few} bytes grew to {many}");
}

#[test]
fn a_tagged_snapshot_does_not_copy_histograms() {
    const TAG_SETS: usize = 1000;
    let metrics = with_tag_sets(TAG_SETS);
    let snapshot = metrics.registry.snapshot_with_tagged_series(1.0);
    let trends = snapshot.tagged.trends.len();
    assert!(trends >= TAG_SETS, "{trends}");
    let bytes = allocated_by(|| metrics.registry.snapshot_with_tagged_series(1.0));
    // Names, tags and statistics take about 1.2 KB, and 4 KB with a copy of the series.
    assert!(bytes < trends * 2048, "{} bytes per trend", bytes / trends);
}
