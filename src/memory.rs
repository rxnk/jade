//! Keeps memory use flat over weeks of uptime.
//!
//! glibc holds on to freed memory per thread, and we start one for every track, so it slowly adds
//! up unless we hand it back.

use std::{sync::Arc, time::Duration};

use crate::{api::AppState, log::megabytes, metrics::Sample};

const EVERY: Duration = Duration::from_secs(60);

/// Call this first, before anything big is allocated.
pub fn set_up() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: only sets numbers inside glibc, fine at any time.
    unsafe {
        // the default is eight arenas per core, and each one hoards memory
        libc::mallopt(libc::M_ARENA_MAX, 4);
        // Keep big blocks on mmap so they go straight back. glibc would otherwise raise this past the size
        // of our frame buffers (250 KB).
        libc::mallopt(libc::M_MMAP_THRESHOLD, 64 * 1024);
    }
}

pub fn give_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: takes glibc's own locks and only touches free memory.
    unsafe {
        libc::malloc_trim(0);
    }
}

pub fn watch(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(EVERY).await;
            state.sources.tidy();
            // can take a few ms, so not on a runtime thread
            let _ = tokio::task::spawn_blocking(|| {
                let before = Sample::take().memory;
                give_back();
                let after = Sample::take().memory;
                tracing::debug!(freed = %megabytes(before.saturating_sub(after)), now = %megabytes(after), "memory tidied");
            })
            .await;
        }
    });
}
