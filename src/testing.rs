//! What the unit tests share.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

/// The folder that holds every folder of these tests.
static ALL: OnceLock<PathBuf> = OnceLock::new();

extern "C" fn remove_all() {
    let _ = ALL.get().map(std::fs::remove_dir_all);
}

/// An empty folder of a test's own. They all go when the tests end, and not one by one before: a test
/// that waits for a file not to appear would pass because its folder is gone.
pub fn temp(name: &str) -> PathBuf {
    static MADE: AtomicU32 = AtomicU32::new(0);
    let all = ALL.get_or_init(|| {
        #[allow(unsafe_code)] // for the tests alone
        // SAFETY: the function only removes files.
        unsafe { libc::atexit(remove_all) };
        let d = std::env::temp_dir().join(format!("v2unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    });
    let d = all.join(format!("{}-{name}", MADE.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&d).unwrap();
    d
}
