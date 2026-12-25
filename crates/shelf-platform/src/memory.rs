//! OS allocator heap-trim hooks for returning freed pages to the kernel.
//!
//! Dropping Rust collections leaves freed arenas resident in the allocator (`glibc` malloc on
//! Linux, `libmalloc` on macOS). Calling [`release_unused_heap`] from idle, trim, and
//! memory-warning hooks asks the platform allocator to release unused pages back to the OS.

/// Asks the OS C allocator to release unused freed heap pages back to the kernel.
///
/// - On macOS (`libmalloc`), calls `malloc_zone_pressure_relief(NULL, 0)` across all zones.
/// - On GNU/Linux (`glibc`), calls `malloc_trim(0)`.
/// - On other targets, this is a safe no-op.
pub fn release_unused_heap() {
    #[cfg(target_os = "macos")]
    macos::release_unused_heap();

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    linux_gnu::release_unused_heap();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::ptr;

    // SAFETY: `malloc_zone_pressure_relief` is exported by macOS libSystem (libmalloc) with C
    // signature `size_t malloc_zone_pressure_relief(malloc_zone_t *zone, size_t goal)`.
    #[expect(
        unsafe_code,
        reason = "libmalloc pressure-relief hook has no safe std wrapper"
    )]
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize) -> usize;
    }

    #[expect(
        unsafe_code,
        reason = "libmalloc pressure-relief hook has no safe std wrapper"
    )]
    pub(super) fn release_unused_heap() {
        // SAFETY: Passing a null zone targets all malloc zones and goal 0 asks libmalloc to
        // release as much reclaimable free memory as possible. The call is thread-safe and does
        // not invalidate any live allocation.
        let _ = unsafe { malloc_zone_pressure_relief(ptr::null_mut(), 0) };
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod linux_gnu {
    use std::ffi::c_int;

    // SAFETY: `malloc_trim` is exported by GNU libc with C signature `int malloc_trim(size_t pad)`.
    #[expect(unsafe_code, reason = "glibc malloc_trim has no safe std wrapper")]
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> c_int;
    }

    #[expect(unsafe_code, reason = "glibc malloc_trim has no safe std wrapper")]
    pub(super) fn release_unused_heap() {
        // SAFETY: `malloc_trim(0)` is safe and thread-safe on GNU libc. It only releases free
        // heap pages back to the OS without invalidating any live allocation.
        let _ = unsafe { malloc_trim(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::release_unused_heap;

    #[test]
    fn release_unused_heap_is_idempotent_and_safe_after_fragmented_frees() {
        release_unused_heap();
        release_unused_heap();

        let mut chunks: Vec<Vec<u8>> = (0u8..64).map(|i| vec![i.wrapping_add(1); 65_536]).collect();
        assert_eq!(chunks.len(), 64);
        assert_eq!(chunks[0][0], 1);
        assert_eq!(chunks[63][0], 64);

        // Drop every other chunk to leave fragmented free space before trimming.
        let mut idx = 0usize;
        chunks.retain(|_| {
            let keep = !idx.is_multiple_of(2);
            idx += 1;
            keep
        });
        assert_eq!(chunks.len(), 32);
        release_unused_heap();

        drop(chunks);
        release_unused_heap();
        release_unused_heap();
    }
}
