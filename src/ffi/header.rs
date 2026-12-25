//! `#include` in an `extern` body (INTERNALS 16.11): the headers read through the C preprocessor
//! of the `c` engine (15.7), kept in the build cache until a file they read changes.

use std::ffi::OsString;
use std::path::Path;

use sha2::{Digest, Sha256};

/// What the preprocessor printed for `lines` (the body's `#include` and `#define` lines), run in
/// `dir` (the `.v2` file's folder), so `"local.h"` is found there whatever the current folder;
/// or why it couldn't, and what to do.
pub(crate) fn preprocess(compiler: &[OsString], lines: &[std::rc::Rc<str>], dir: &Path) -> Result<String, (String, Option<String>)> {
    let mut argv: Vec<OsString> = compiler.to_vec();
    for a in ["-E", "-x", "c", "-I"] {
        argv.push(a.into());
    }
    argv.push(dir.as_os_str().to_os_string());
    argv.push("-".into());
    let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut hasher = Sha256::new();
    for a in &argv {
        hasher.update(a.as_encoded_bytes());
        hasher.update([0]);
    }
    hasher.update(input.as_bytes());
    let key: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let entry = crate::build::cache::root().map(|r| r.join("headers").join(format!("{}.i", &key[..32])));
    if let Some(text) = entry.as_deref().and_then(|e| cached(e, dir)) {
        return Ok(text);
    }
    // Diagnostics in English, whatever the user's locale (15.7).
    let env = [(OsString::from("LC_ALL"), OsString::from("C"))];
    let done = crate::engines::process::run_captured_as(&argv, None, Some(dir), &env, None, Some(input.into_bytes())).map_err(|e| (e.message, None))?;
    crate::engines::process::stop_if_interrupted();
    let out = String::from_utf8_lossy(&done.stdout).into_owned();
    if !done.status.success() {
        let err = String::from_utf8_lossy(&done.stderr);
        // `<stdin>:1:10: fatal error: sqlite3.h: No such file or directory`: its message.
        let first = err.lines().find(|l| l.contains("error")).unwrap_or(err.lines().next().unwrap_or(""));
        let why = first.split_once("error: ").map_or(first, |(_, m)| m).trim().to_string();
        let hint = why
            .contains("No such file")
            .then(|| "install the library's development files (on Debian and Ubuntu its -dev package, as in libsqlite3-dev), or write the declarations in the body".to_string());
        return Err((format!("cannot read the headers: {why}"), hint));
    }
    if let Some(entry) = entry {
        store(&entry, &out, dir);
    }
    Ok(out)
}

/// The files the preprocessor read, from its line markers (`# 1 "/usr/include/sqlite3.h"`; a
/// `"local.h"` is in `dir`, where it ran).
fn read_files(text: &str, dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for line in text.lines().filter(|l| l.starts_with("# ")) {
        let Some(start) = line.find('"') else { continue };
        let Some(len) = line[start + 1..].find('"') else { continue };
        let file = &line[start + 1..start + 1 + len];
        if file.starts_with('<') {
            continue;
        }
        let file = dir.join(file).to_string_lossy().into_owned();
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// A file's size and modification time, as the cache compares them.
fn stamp(path: &Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{} {}", m.len(), t.as_nanos()))
}

/// A cache entry: `v2-header 1`, then `<size> <mtime> <path>` per file read, `--`, then the text.
/// `None` when it is missing or a file it read has changed.
fn cached(entry: &Path, dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(entry).ok()?;
    let rest = text.strip_prefix("v2-header 1\n")?;
    let (stamps, body) = rest.split_once("--\n")?;
    for line in stamps.lines() {
        let mut parts = line.splitn(3, ' ');
        let (size, time, path) = (parts.next()?, parts.next()?, parts.next()?);
        if stamp(&dir.join(path))? != format!("{size} {time}") {
            return None;
        }
    }
    Some(body.to_string())
}

/// Best effort: a cache that can't be written only costs the next run a preprocessor run.
fn store(entry: &Path, text: &str, dir: &Path) {
    let Some(folder) = entry.parent() else { return };
    if std::fs::create_dir_all(folder).is_err() {
        return;
    }
    let mut out = String::from("v2-header 1\n");
    for file in read_files(text, dir) {
        let Some(s) = stamp(Path::new(&file)) else { return };
        out.push_str(&format!("{s} {file}\n"));
    }
    out.push_str("--\n");
    out.push_str(text);
    let tmp = entry.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, out).is_ok() && std::fs::rename(&tmp, entry).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn line_markers_name_the_files_read() {
        let text = "# 0 \"<stdin>\"\n# 1 \"/usr/include/sqlite3.h\" 1 3 4\nint f(void);\n# 2 \"/usr/include/stdarg.h\" 1\n# 5 \"/usr/include/sqlite3.h\" 2\n# 1 \"local.h\" 1\n";
        let dir = std::path::Path::new("/home/me/script");
        assert_eq!(super::read_files(text, dir), vec!["/usr/include/sqlite3.h", "/usr/include/stdarg.h", "/home/me/script/local.h"]);
    }
}
