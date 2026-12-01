//! Library resolution and loading (INTERNALS 16.1, 16.2).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

/// A loaded library. Never unloaded: function values outlive scopes, and libraries hold atexit
/// handlers and thread-locals (16.2).
pub struct LoadedLib {
    /// The spec as the `extern` statement wrote it: `m`, `sqlite3`, `./native/libfoo.so`.
    pub spec: String,
    /// Where it was loaded from, as messages show it: a full path, or the candidate the system
    /// search found (`libm.so.6`).
    pub shown: String,
    lib: libloading::Library,
}

impl std::fmt::Debug for LoadedLib {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<library {} ({})>", self.spec, self.shown)
    }
}

impl LoadedLib {
    /// The address of `name`, or `None` when the library doesn't have it.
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
        "c" => (c_runtime(), false),
        "m" => (math_library(), false),
        _ if spec.contains(['/', '\\']) => {
            let path = std::path::absolute(file_dir.join(spec)).unwrap_or_else(|_| file_dir.join(spec));
            // Loaded first: macOS's system libraries load by path from the dyld cache, with no
            // file on disk. Only a failed load of a path that isn't there is "not found".
            return match open_path(&path, spec) {
                Ok(lib) => Ok(lib),
                Err(_) if !path.exists() => {
                    tried.push(format!("{}: not found", path.display()));
                    Err(refused(tried, Some(HINT)))
                }
                Err(why) => {
                    tried.push(format!("{}: {why}", path.display()));
                    Err(refused(tried, None))
                }
            };
        }
        _ if is_file_name(spec) => (vec![spec.to_string()], true),
        _ => (bare_candidates(spec), true),
    };
    // 1. The `.v2` file's folder: the first candidate there is loaded, and the search stops,
    // even when that load fails (a 32-bit library is never silently replaced by another).
    if search_dir {
        let dir = std::path::absolute(file_dir).unwrap_or_else(|_| file_dir.to_path_buf());
        let found = candidates.iter().map(|c| dir.join(c)).find(|p| p.is_file()).or_else(|| versioned(&dir, &candidates));
        match found {
            Some(path) => {
                return open_path(&path, spec).map_err(|why| {
                    tried.push(format!("{}: {why}", path.display()));
                    refused(std::mem::take(&mut tried), None)
                })
            }
            None => tried.extend(candidates.iter().map(|c| format!("{}: not found", dir.join(c).display()))),
        }
    }
    // 2. The system's own search.
    match system(&candidates, spec, &mut tried) {
        Some(lib) => Ok(lib),
        None => Err(refused(tried, Some(HINT))),
    }
}

/// `"c"`: the C runtime.
fn c_runtime() -> Vec<String> {
    let names: &[&str] = if cfg!(windows) {
        &["ucrtbase.dll", "msvcrt.dll"]
    } else if cfg!(target_os = "macos") {
        &["/usr/lib/libSystem.B.dylib"]
    } else {
        &["libc.so.6", "libc.so"]
    };
    names.iter().map(|s| s.to_string()).collect()
}

/// `"m"`: the math library; on Linux libm first, then libc (musl keeps libm in libc).
fn math_library() -> Vec<String> {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return c_runtime();
    }
    let mut names = vec!["libm.so.6".to_string(), "libm.so".to_string()];
    names.extend(c_runtime());
    names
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

/// A bare name's candidates per platform.
fn bare_candidates(name: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("{name}.dll"), format!("lib{name}.dll")]
    } else if cfg!(target_os = "macos") {
        vec![format!("lib{name}.dylib"), format!("{name}.dylib")]
    } else {
        vec![format!("lib{name}.so"), format!("{name}.so")]
    }
}

/// Linux: the highest-versioned `<candidate>.<digits>[.<digits>…]` in `dir`, for candidates
/// that end in `.so` (`libsqlite3.so.0` for `libsqlite3.so`).
fn versioned(dir: &Path, candidates: &[String]) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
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

/// A compiled block's library, by its full path (15.8): the system's text when it doesn't load.
pub fn load_path(path: &Path) -> Result<&'static LoadedLib, String> {
    open_path(path, &path.display().to_string())
}

/// Load a library by its full path, once per path.
fn open_path(path: &Path, spec: &str) -> Result<&'static LoadedLib, String> {
    let key = path.to_string_lossy().into_owned();
    if let Some(lib) = LIBS.with(|l| l.borrow().get(&key).copied()) {
        return Ok(lib);
    }
    let lib = open_file(path).map_err(|e| reworded(&e, true))?;
    Ok(remember(key, spec, path.display().to_string(), lib))
}

fn remember(key: String, spec: &str, shown: String, lib: libloading::Library) -> &'static LoadedLib {
    let lib: &'static LoadedLib = Box::leak(Box::new(LoadedLib { spec: spec.to_string(), shown, lib }));
    LIBS.with(|l| l.borrow_mut().insert(key, lib));
    lib
}

/// Step 2 (16.2): the system's search, every attempt recorded in `tried`.
fn system(candidates: &[String], spec: &str, tried: &mut Vec<String>) -> Option<&'static LoadedLib> {
    for c in candidates {
        // macOS: never a bare dlopen, which searches the current folder; its system libraries
        // live in the dyld cache, so fixed folders are tried without checking that files exist.
        if cfg!(target_os = "macos") && !c.starts_with('/') {
            for dir in ["/opt/homebrew/lib", "/usr/local/lib", "/usr/lib"] {
                let path = Path::new(dir).join(c);
                match open_path(&path, spec) {
                    Ok(lib) => return Some(lib),
                    Err(why) => tried.push(format!("{}: {why}", path.display())),
                }
            }
            continue;
        }
        let key = format!("system:{c}");
        if let Some(lib) = LIBS.with(|l| l.borrow().get(&key).copied()) {
            return Some(lib);
        }
        match open_system(c) {
            Ok(lib) => return Some(remember(key, spec, c.clone(), lib)),
            Err(e) => tried.push(format!("{c} (system): {}", reworded(&e, false))),
        }
    }
    // Linux: `sqlite3` finds `libsqlite3.so.0` without the -dev package's symlink.
    if cfg!(target_os = "linux") {
        for dir in linux_dirs() {
            if let Some(path) = versioned(Path::new(&dir), candidates) {
                match open_path(&path, spec) {
                    Ok(lib) => return Some(lib),
                    Err(why) => tried.push(format!("{}: {why}", path.display())),
                }
            }
        }
    }
    None
}

/// The folders of Linux's versioned match, in order.
fn linux_dirs() -> Vec<String> {
    let env = if cfg!(target_env = "musl") { "musl" } else { "gnu" };
    let triple = format!("{}-linux-{env}", std::env::consts::ARCH);
    vec![format!("/lib/{triple}"), format!("/usr/lib/{triple}"), "/lib64".into(), "/usr/lib64".into(), "/lib".into(), "/usr/lib".into(), "/usr/local/lib".into()]
}

#[cfg(unix)]
fn open_file(path: &Path) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
    // SAFETY: loading runs the library's initializers; `extern` is trusted code (DOCS 16).
    unsafe { Library::open(Some(path), RTLD_NOW | RTLD_LOCAL) }.map(Into::into)
}

#[cfg(unix)]
fn open_system(name: &str) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
    // SAFETY: as in `open_file`.
    unsafe { Library::open(Some(name), RTLD_NOW | RTLD_LOCAL) }.map(Into::into)
}

/// A full path: its dependencies are searched in its own folder first (16.2). libloading sets
/// `SEM_FAILCRITICALERRORS` around the load, so a bad image never opens a dialog.
#[cfg(windows)]
fn open_file(path: &Path) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::windows::{Library, LOAD_WITH_ALTERED_SEARCH_PATH};
    // SAFETY: as on Unix.
    unsafe { Library::load_with_flags(path, LOAD_WITH_ALTERED_SEARCH_PATH) }.map(Into::into)
}

/// The standard search, without the current folder (main calls `SetDllDirectoryW(L"")`).
#[cfg(windows)]
fn open_system(name: &str) -> Result<libloading::Library, libloading::Error> {
    use libloading::os::windows::Library;
    // SAFETY: as on Unix.
    unsafe { Library::load_with_flags(name, 0) }.map(Into::into)
}

/// The system's own text for a failed load (`dlerror()` on Unix, the Windows message), with
/// Windows' 126 and 193 said plainly for a file that exists.
fn reworded(e: &libloading::Error, exists: bool) -> String {
    let text = std::error::Error::source(e).map_or_else(|| e.to_string(), |s| s.to_string());
    if cfg!(windows) && exists {
        if text.ends_with("(os error 126)") {
            return "found, but a library it depends on could not be loaded (os error 126)".into();
        }
        if text.ends_with("(os error 193)") {
            return "not a library for this machine — 32-bit or another architecture? (os error 193)".into();
        }
    }
    text
}

/// Windows: before anything loads, the current folder leaves the DLL search (16.2).
#[cfg(windows)]
pub fn no_dll_from_cwd() {
    let empty: [u16; 1] = [0];
    // SAFETY: a null-terminated empty string.
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDllDirectoryW(empty.as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_and_candidates() {
        assert!(is_file_name("libfoo.so") && is_file_name("foo.DLL") && is_file_name("libz.so.1.3") && is_file_name("x.dylib"));
        assert!(!is_file_name("sqlite3") && !is_file_name("libz.so.x") && !is_file_name("libz.so.") && !is_file_name("libz.so.1.") && !is_file_name("libsomething"));
        let bare = bare_candidates("sqlite3");
        if cfg!(windows) {
            assert_eq!(bare, ["sqlite3.dll", "libsqlite3.dll"]);
        } else if cfg!(target_os = "macos") {
            assert_eq!(bare, ["libsqlite3.dylib", "sqlite3.dylib"]);
        } else {
            assert_eq!(bare, ["libsqlite3.so", "sqlite3.so"]);
            assert_eq!(math_library(), ["libm.so.6", "libm.so", "libc.so.6", "libc.so"]);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_highest_version_in_a_folder() {
        let dir = std::env::temp_dir().join(format!("v2-versioned-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["libq.so.1", "libq.so.10", "libq.so.9.9", "libq.so.x", "libqq.so.99"] {
            std::fs::write(dir.join(n), b"").unwrap();
        }
        assert_eq!(versioned(&dir, &["libq.so".into()]), Some(dir.join("libq.so.10")));
        assert_eq!(versioned(&dir, &["libnone.so".into()]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_c_runtime_loads_and_has_strlen() {
        let lib = load("c", Path::new(".")).unwrap_or_else(|e| panic!("{}", e.message));
        assert!(lib.symbol("strlen").is_some());
        assert!(lib.symbol("v2_no_such_symbol").is_none());
        // Loaded once: the same library again.
        assert!(std::ptr::eq(lib, load("c", Path::new(".")).ok().unwrap()));
    }
}
