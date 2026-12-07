//! The built-in engine adapters `py.py`, `js.js` and `lua.lua`, embedded with `include_str!` and
//! written into the run dir when their session first starts; never read from the project or
//! `PATH`, and from `~/.v2` only as Python's compiled code, which `boot.py` keeps in the
//! owner-only cache (INTERNALS 14.1, 20.2).

use std::io::Write;
use std::path::PathBuf;

/// The Python adapter (14.3).
pub const PY: &str = include_str!("py.py");

/// What starts the Python adapter: py.py's code from the cache, or compiled (14.1). Written as
/// `py_boot` makes it.
const PY_BOOT: &str = include_str!("py_boot.py");

/// The JavaScript adapter, which also runs ts blocks (14.4).
pub const JS: &str = include_str!("js.js");

/// The Lua adapter (14.6), for Lua 5.4 and 5.5.
pub const LUA: &str = include_str!("lua.lua");

/// The adapter a built-in bridged engine's session runs: its file name and text.
pub fn for_session(key: &str) -> Option<(&'static str, &'static str)> {
    match key {
        "py" => Some(("py.py", PY)),
        "js" => Some(("js.cjs", JS)),
        "lua" => Some(("lua.lua", LUA)),
        _ => None,
    }
}

/// boot.py's text: `PY_BOOT` with `py_code`'s name on its `CACHE = b""` line (left empty with no
/// usable `~/.v2`). In the file, not the environment: code that runs in the worker before boot.py
/// (sitecustomize, `.pth` files) never sees it, and no variable can point it elsewhere (14.1).
pub fn py_boot() -> String {
    boot_text(py_code().unwrap_or_default().as_encoded_bytes())
}

/// `PY_BOOT` with `name` as the bytes literal on its `CACHE` line, every byte that could end or
/// bend the literal escaped.
fn boot_text(name: &[u8]) -> String {
    use std::fmt::Write;
    let mut line = String::from("CACHE = b\"");
    for &b in name {
        if (b' '..=b'~').contains(&b) && b != b'"' && b != b'\\' {
            line.push(b as char);
        } else {
            let _ = write!(line, "\\x{b:02x}");
        }
    }
    line.push('"');
    PY_BOOT.replacen("CACHE = b\"\"", &line, 1)
}

/// What boot.py reads py.py's compiled code from and writes it to: `~/.v2/cache/adapters/
/// py-<k>`, `k` the first 16 hex digits of sha256(py.py), the folder owner-only (0700 on Unix);
/// boot.py adds what its Python changes. `None` with no usable `~/.v2` (18.1): no cache then.
fn py_code() -> Option<std::ffi::OsString> {
    use sha2::Digest;
    let home = crate::config::home_dir().filter(|h| h.is_dir())?;
    let dir = home.join(".v2").join("cache").join("adapters");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).ok()?;
    let k: String = sha2::Sha256::digest(PY.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect();
    Some(dir.join(format!("py-{k}")).into_os_string())
}

/// `<run>/adapters/<file>`, created new (0600 on Unix) with `text` (14.1, 20.3). A session
/// starts once per run, so each adapter is written once.
pub fn materialize(file: &str, text: &str) -> Result<PathBuf, String> {
    let dir = crate::config::rundir::run_dir()?.join("adapters");
    let failed = |e: std::io::Error| {
        let lang = language(file);
        let why = crate::syntax::span::os_message(&e);
        // ENOSPC (Linux, macOS) and ERROR_DISK_FULL / ERROR_HANDLE_DISK_FULL (Windows).
        let full = if cfg!(windows) { matches!(e.raw_os_error(), Some(112 | 39)) } else { e.raw_os_error() == Some(28) };
        if full {
            let temp = dir.parent().and_then(|d| d.parent()).unwrap_or(&dir);
            let var = if cfg!(windows) { "TEMP" } else { "TMPDIR" };
            return format!("cannot start {lang}: the temp folder {} is full ({why}): free some space there, or set {var} to a folder with room", temp.display());
        }
        format!("cannot start {lang}: V2 couldn't write its worker for it into {}: {why}", dir.display())
    };
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(failed(e)),
    }
    #[cfg(unix)]
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).map_err(failed)?;
    let path = dir.join(file);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let write = |mut f: std::fs::File| {
        #[cfg(unix)]
        f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        f.write_all(text.as_bytes())
    };
    options.open(&path).and_then(write).map_err(failed)?;
    Ok(path)
}

/// The language an adapter file starts, for its errors (20.3).
fn language(file: &str) -> &'static str {
    match file {
        "py.py" | "boot.py" => "Python",
        "lua.lua" => "Lua",
        _ => "Node.js",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_py_holds_the_cache_name_as_escaped_bytes() {
        assert_eq!(PY_BOOT.matches("CACHE = b\"\"").count(), 1);
        assert_eq!(boot_text(b""), PY_BOOT);
        let text = boot_text(b"/h\"o\\me/\n\xff/py-1");
        assert!(text.contains("\nCACHE = b\"/h\\x22o\\x5cme/\\x0a\\xff/py-1\"\n"), "{text}");
        assert!(!text.contains("CACHE = b\"\""));
    }

    #[test]
    fn a_write_that_fails_names_the_language() {
        assert_eq!(language("boot.py"), "Python");
        assert_eq!(language("py.py"), "Python");
        assert_eq!(language("lua.lua"), "Lua");
        assert_eq!(language("js.cjs"), "Node.js");
    }
}
