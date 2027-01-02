//! The native memory that retained HTTP responses use. This has its own test binary,
//! with a single test, because it counts the allocations of the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use k6_core::backpressure::Backpressure;
use k6_core::traits::{HttpClient, HttpRequest, HttpResponse, ResponseBody, Timings};
use k6_js::{api, runtime};

struct CountingAllocator;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: defers to the system allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// QuickJS allocates with `malloc`, so this counts only what its heap limit does not.
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const RESPONSES: usize = 200;
const HEADER_BYTES: usize = 16 * 1024;

struct LargeHeaderClient;

impl HttpClient for LargeHeaderClient {
    async fn send(&self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        Ok(HttpResponse {
            method: req.method,
            redirects: Vec::new(),
            status: 200,
            headers: vec![("x-large".into(), "v".repeat(HEADER_BYTES))],
            body: ResponseBody::Discarded,
            timings: Timings::default(),
            completed_at: SystemTime::now(),
            url: req.url,
            data_sent: 0,
            data_received: 0,
        })
    }
}

#[test]
fn responses_keep_no_native_headers_once_read() {
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let rt = runtime::create_runtime().unwrap();
    let ctx = runtime::create_context(&rt).unwrap();
    ctx.with(|ctx| {
        let client = Arc::new(LargeHeaderClient);
        let backpressure = Backpressure::new(1);
        api::http::register(&ctx, tokio.handle().clone(), client, backpressure).unwrap();
        ctx.eval::<(), _>("http.get('http://x/').headers; globalThis.kept = [];")
            .unwrap();
    });

    let retained_by = |use_response: &str| {
        let before = LIVE.load(Ordering::Relaxed);
        ctx.with(|ctx| {
            let script = format!(
                "for (let i = 0; i < {RESPONSES}; i++) {{
                    const r = http.get('http://x/');
                    {use_response};
                    kept.push(r);
                }}"
            );
            ctx.eval::<(), _>(script).unwrap();
        });
        let retained = LIVE.load(Ordering::Relaxed).saturating_sub(before);
        ctx.with(|ctx| ctx.eval::<(), _>("kept.length = 0").unwrap());
        rt.run_gc();
        let leaked = LIVE.load(Ordering::Relaxed).saturating_sub(before);
        (retained, leaked)
    };

    let all_headers = RESPONSES * HEADER_BYTES;
    let (retained, _) = retained_by("");
    assert!(retained >= all_headers, "counts native headers: {retained}");

    for use_response in [
        "if (r.headers['x-large'].length !== 16384) throw new Error('headers')",
        "r.headers; delete r.headers",
        "r.headers = {}",
        "Object.freeze(r); r.headers",
        // Only a traced value lets the garbage collector free this cycle.
        "Object.freeze(r); r.headers.response = r; r.timings.response = r",
    ] {
        let (retained, leaked) = retained_by(use_response);
        assert!(retained < all_headers / 10, "{use_response}: {retained}");
        assert!(
            leaked < all_headers / 100,
            "{use_response}: {leaked} leaked"
        );
    }
}
