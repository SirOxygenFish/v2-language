//! Library resolution and loading (INTERNALS 16.1, 16.2).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

/// A loaded library. Never unloaded: function values outlive scopes, and libraries hold atexit
/// handlers and thread-locals (16.2).
pub struct LoadedLib {
    /// Where it was loaded from, as messages show it: a full path, or the candidate the system
    /// search found (`libm.so.6`).
    pub shown: String,
    lib: libloading::Library,
}

impl LoadedLib {
    /// The address of `name`, or `None` when the library doesn't have it.
    #[allow(unsafe_code)] // `dlsym`, which can't know the type of what it finds.
    pub fn symbol(&self, name: &str) -> Option<*mut c_void> {
        // SAFETY: only the address is taken; nothing is called or read through it here.
        let sym: libloading::Symbol<'_, unsafe extern "C" fn()> = unsafe { self.lib.get(name.as_bytes()) }.ok()?;
        Some(*sym as *mut c_void)
    }
}

thread_local! {
    /// Libraries by absolute path or `system:<candidate>` (16.2).
    static LIBS: RefCell<HashMap<String, &'static LoadedLib>> = RefCell::new(HashMap::new());
}

/// A failed load: the message (`cannot load library 'x'` and every attempt, one per line) and
/// whether the library was found at all (then the hint says where to put it).
pub struct LoadError {
    pub message: String,
    pub hint: Option<&'static str>,
}

const HINT: &str = "put the library next to the script or give its path";

/// Resolve and load `spec` for a `.v2` file in `file_dir` (16.2).
pub fn load(spec: &str, file_dir: &Path) -> Result<&'static LoadedLib, LoadError> {
    let mut tried: Vec<String> = Vec::new();
    let refused = |tried: Vec<String>, hint: Option<&'static str>| {
        let mut message = format!("cannot load library '{spec}'");
        for t in tried {
            message.push_str("\n  ");
            message.push_str(&t);
        }
        LoadError { message, hint }
    };
    let (candidates, search_dir) = match spec {
        "c" | "m" => (candidates(spec), false),
        _ if spec.contains('/') => {
            let path = std::path::absolute(file_dir.join(spec)).unwrap_or_else(|_| file_dir.join(spec));
            // Only a failed load of a path that isn't there is "not found".
            return load_path(&path).map_err(|why| {
                if path.exists() {
                    refused(vec![format!("{}: {why}", path.display())], None)
                } else {
                    refused(vec![format!("{}: not found", path.display())], Some(HINT))
                }
            });
        }
        _ => (candidates(spec), true),
    };
    // 1. The `.v2` file's folder: the first candidate there is loaded, and the search stops,
    // even when that load fails (a 32-bit library is never silently replaced by another).
    if search_dir {
        let dir = std::path::absolute(file_dir).unwrap_or_else(|_| file_dir.to_path_buf());
        let found = candidates.iter().map(|c| dir.join(c)).find(|p| p.is_file()).or_else(|| versioned(&dir, &candidates));
        match found {
            Some(path) => return load_path(&path).map_err(|why| refused(vec![format!("{}: {why}", path.display())], None)),
            None => tried.extend(candidates.iter().map(|c| format!("{}: not found", dir.join(c).display()))),
        }
    }
    // 2. The system's own search.
    match system(&candidates, &mut tried) {
        Some(lib) => Ok(lib),
        None => Err(refused(tried, Some(HINT))),
    }
}

/// The files a library's name stands for, in the order they are tried (16.2).
fn candidates(spec: &str) -> Vec<String> {
    match spec {
        "c" => vec!["libc.so.6".into(), "libc.so".into()],
        "m" => vec!["libm.so.6".into(), "libm.so".into(), "libc.so.6".into(), "libc.so".into()],
        _ if is_file_name(spec) => vec![spec.into()],
        _ => vec![format!("lib{spec}.so"), format!("{spec}.so")],
    }
}

/// A file name: ends in `.dll`, `.dylib`, `.so` or `.so.N…`.
fn is_file_name(spec: &str) -> bool {
    let lower = spec.to_ascii_lowercase();
    if lower.ends_with(".dll") || lower.ends_with(".dylib") || lower.ends_with(".so") {
        return true;
    }
    match lower.find(".so.") {
        Some(i) => lower[i + 4..].split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The highest-versioned `<candidate>.<digits>[.<digits>…]` in `dir`, for candidates
/// that end in `.so` (`libsqlite3.so.0` for `libsqlite3.so`).
fn versioned(dir: &Path, candidates: &[String]) -> Option<PathBuf> {
    let names: Vec<String> = std::fs::read_dir(dir).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    for c in candidates.iter().filter(|c| c.ends_with(".so")) {
        let best = names
            .iter()
            .filter_map(|n| {
                let v = n.strip_prefix(c.as_str())?.strip_prefix('.')?;
                let parts: Option<Vec<u64>> = v.split('.').map(|p| if p.bytes().all(|b| b.is_ascii_digit()) { p.parse().ok() } else { None }).collect();
                Some((parts?, n))
            })
            .filter(|(_, n)| dir.join(n).is_file())
            .max_by(|a, b| a.0.cmp(&b.0));
        if let Some((_, n)) = best {
            return Some(dir.join(n));
        }
    }
    None
}

/// Whether a library was loaded from this full path in this run.
pub fn is_loaded(path: &Path) -> bool {
    LIBS.with(|l| l.borrow().contains_key(&*path.to_string_lossy()))
}

/// Load a library by its full path, once per path (a compiled block's too, 15.8): the system's
/// text when it doesn't load.
pub fn load_path(path: &Path) -> Result<&'static LoadedLib, String> {
    let key = path.to_string_lossy().into_owned();
    if let Some(lib) = LIBS.with(|l| l.borrow().get(&key).copied()) {
        return Ok(lib);
    }
    let lib = open(path).map_err(|e| reworded(&e))?;
    Ok(remember(key, path.display().to_string(), lib))
}

fn remember(key: String, shown: String, lib: libloading::Library) -> &'static LoadedLib {
    let lib: &'static LoadedLib = Box::leak(Box::new(LoadedLib { shown, lib }));
    LIBS.with(|l| l.borrow_mut().insert(key, lib));
    lib
}

/// Step 2 (16.2): the system's search, every attempt recorded in `tried`.
fn system(candidates: &[String], tried: &mut Vec<String>) -> Option<&'static LoadedLib> {
    for c in candidates {
        let key = format!("system:{c}");
        if let Some(lib) = LIBS.with(|l| l.borrow().get(&key).copied()) {
            return Some(lib);
        }
        match open(c) {
            Ok(lib) => return Some(remember(key, c.clone(), lib)),
            Err(e) => tried.push(format!("{c} (system): {}", reworded(&e))),
        }
    }
    // Linux: `sqlite3` finds `libsqlite3.so.0` without the -dev package's symlink.
    for dir in DIRS {
        if let Some(path) = versioned(Path::new(dir), candidates) {
            match load_path(&path) {
                Ok(lib) => return Some(lib),
                Err(why) => tried.push(format!("{}: {why}", path.display())),
            }
        }
    }
    None
}

/// The folders of the versioned match, in order.
const DIRS: [&str; 7] = ["/lib/x86_64-linux-gnu", "/usr/lib/x86_64-linux-gnu", "/lib64", "/usr/lib64", "/lib", "/usr/lib", "/usr/local/lib"];

/// A library by its path, or by a name the system looks for.
#[allow(unsafe_code)] // It runs the library's code.
fn open(file: impl libloading::AsFilename) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
    super::crash::watch();
    // SAFETY: loading runs the library's initializers; `extern` is trusted code (DOCS 16).
    unsafe { Library::open(Some(file), RTLD_NOW | RTLD_LOCAL) }.map(Into::into)
}

/// The system's own text for a failed load (`dlerror()`).
fn reworded(e: &libloading::Error) -> String {
    std::error::Error::source(e).map_or_else(|| e.to_string(), |s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert!(is_file_name("libfoo.so") && is_file_name("foo.DLL") && is_file_name("libz.so.1.3") && is_file_name("x.dylib"));
        assert!(!is_file_name("sqlite3") && !is_file_name("libz.so.x") && !is_file_name("libz.so.") && !is_file_name("libz.so.1.") && !is_file_name("libsomething"));
        assert_eq!(candidates("m"), ["libm.so.6", "libm.so", "libc.so.6", "libc.so"]);
        assert_eq!(candidates("c"), ["libc.so.6", "libc.so"]);
        assert_eq!(candidates("sqlite3"), ["libsqlite3.so", "sqlite3.so"]);
        assert_eq!(candidates("libz.so.1"), ["libz.so.1"]);
    }

    #[test]
    fn the_highest_version_in_a_folder() {
        let dir = crate::testing::temp("versioned");
        for n in ["libq.so.1", "libq.so.10", "libq.so.9.9", "libq.so.x", "libqq.so.99"] {
            std::fs::write(dir.join(n), b"").unwrap();
        }
        assert_eq!(versioned(&dir, &["libq.so".into()]), Some(dir.join("libq.so.10")));
        assert_eq!(versioned(&dir, &["libnone.so".into()]), None);
    }

    #[test]
    fn a_backslash_is_part_of_a_librarys_name() {
        let e = load(r"a\b", Path::new("/nonexistent")).err().unwrap();
        assert!(e.message.contains(r"/nonexistent/liba\b.so: not found"), "{}", e.message);
    }

    #[test]
    fn the_c_runtime_loads_and_has_strlen() {
        let lib = load("c", Path::new(".")).unwrap_or_else(|e| panic!("{}", e.message));
        assert!(lib.symbol("strlen").is_some());
        assert!(lib.symbol("v2_no_such_symbol").is_none());
        // Loaded once: the same library again.
        assert!(std::ptr::eq(lib, load("c", Path::new(".")).ok().unwrap()));
        assert_eq!((lib.shown.as_str(), load("m", Path::new(".")).ok().unwrap().shown.as_str()), ("libc.so.6", "libm.so.6"));
    }
}
