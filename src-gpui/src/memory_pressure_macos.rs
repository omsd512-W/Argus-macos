//! Keep optional rendering allocations inside the memory the system has left.
//!
//! The collector tells what is left and whether the system calls memory short,
//! and `malloc_zone_pressure_relief` hands unused pages back to the system the
//! way the Windows host compacts its heaps. Everything here does the same job
//! as the Windows module's functions; the numbers come from this platform's own
//! sources.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut core::ffi::c_void, goal: usize) -> usize;
}

pub(crate) fn available_memory() -> usize {
    static AVAILABLE: AtomicUsize = AtomicUsize::new(usize::MAX);
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let due = LAST
        .lock()
        .map(|mut last| {
            let due = last.is_none_or(|at| at.elapsed() >= Duration::from_millis(100));
            if due {
                *last = Some(Instant::now());
            }
            due
        })
        .unwrap_or(false);
    if due && let Some(bytes) = argus_core::mac::available_memory() {
        AVAILABLE.store(
            usize::try_from(bytes).unwrap_or(usize::MAX),
            Ordering::Relaxed,
        );
    }
    AVAILABLE.load(Ordering::Relaxed)
}

pub(crate) fn decommit_unused_heaps() {
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

pub(crate) fn release_process_memory() {
    decommit_unused_heaps();
}

pub(crate) fn reduced(headroom: usize, was_reduced: bool) -> bool {
    headroom < if was_reduced { 64 << 20 } else { 32 << 20 }
}

#[cfg(test)]
mod tests {
    use super::{available_memory, reduced};

    #[test]
    fn what_is_left_is_read_from_the_system() {
        // Without an answer it would stay at its first value, without limit.
        assert!(available_memory() < 1 << 50);
    }

    #[test]
    fn recovery_keeps_a_margin_to_avoid_rebuilding_under_pressure() {
        assert!(reduced(16 << 20, false));
        assert!(reduced(48 << 20, true));
        assert!(!reduced(48 << 20, false));
        assert!(!reduced(64 << 20, true));
    }
}
