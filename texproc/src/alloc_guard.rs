//! Global allocator that waits out a temporary memory shortage.
//!
//! Rust aborts the process the moment an allocation fails, and that abort is
//! not a panic: nothing can catch it and a windowed program just disappears.
//! The batch memory budget keeps allocations from failing in the first place;
//! this is the backstop for when the estimate is off or another program takes
//! the memory mid-batch. A failed allocation is retried while the other worker
//! threads finish and free theirs, so the batch slows down instead of dying.
//! Only when nothing frees up within [`WAIT_LIMIT`] is the failure reported to
//! the hook (so the abort leaves a trace) and returned to the caller.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

const WAIT_STEP: Duration = Duration::from_millis(50);
const WAIT_LIMIT: Duration = Duration::from_secs(30);

static FAILURE_HOOK: AtomicUsize = AtomicUsize::new(0);
static REPORTING: AtomicBool = AtomicBool::new(false);

/// Register `hook(bytes)`, called once before an allocation failure is handed
/// back to Rust (which then aborts). Memory is exhausted when it runs.
pub fn set_failure_hook(hook: fn(usize)) {
    FAILURE_HOOK.store(hook as usize, Ordering::Relaxed);
}

/// Install with `#[global_allocator] static ALLOC: PatientAlloc = PatientAlloc;`.
pub struct PatientAlloc;

fn retry(size: usize, attempt: impl Fn() -> *mut u8) -> *mut u8 {
    let started = Instant::now();
    while started.elapsed() < WAIT_LIMIT {
        std::thread::sleep(WAIT_STEP);
        let pointer = attempt();
        if !pointer.is_null() {
            return pointer;
        }
    }
    // The hook may allocate; the guard stops a failure inside it from recursing.
    let hook = FAILURE_HOOK.load(Ordering::Relaxed);
    if hook != 0 && !REPORTING.swap(true, Ordering::Relaxed) {
        // SAFETY: the only writer is `set_failure_hook`, which stores a `fn(usize)`.
        let hook: fn(usize) = unsafe { std::mem::transmute(hook) };
        hook(size);
        REPORTING.store(false, Ordering::Relaxed);
    }
    std::ptr::null_mut()
}

// SAFETY: every method forwards to `System` with the caller's arguments and
// returns either its result or null, which `GlobalAlloc` allows.
unsafe impl GlobalAlloc for PatientAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc(layout);
        if !pointer.is_null() {
            return pointer;
        }
        retry(layout.size(), || System.alloc(layout))
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc_zeroed(layout);
        if !pointer.is_null() {
            return pointer;
        }
        retry(layout.size(), || System.alloc_zeroed(layout))
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let grown = System.realloc(pointer, layout, new_size);
        if !grown.is_null() {
            return grown;
        }
        retry(new_size, || System.realloc(pointer, layout, new_size))
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout)
    }
}
