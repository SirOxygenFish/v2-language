//! The build cache (INTERNALS 15.6).
//!
//! An entry `~/.v2/cache/build/<k>/` holds only the artifact and `build.log`; it appears through
//! one atomic rename of a temp folder, so concurrent builders may both compile and the first
//! rename wins. Without a usable home folder, builds go to the run dir and nothing is cached.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};

/// Bumped by any change to the host contract that `v2.h`'s text doesn't show (15.4).
pub const V2ABI: u32 = 1;

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// What the key covers (15.6), in this order.
pub struct KeyParts<'a> {
    pub engine: &'a str,
    pub mode: &'a str,
    pub command: Option<&'a [String]>,
    pub flags: &'a [String],
    pub prelude: &'a str,
    pub source: &'a str,
    pub ordinal: u32,
    pub headers: &'a [String],
}

/// `hex(sha256(serde_json::to_string(&key)))`: fixed field order, no whitespace.
pub fn key(p: &KeyParts<'_>) -> String {
    let key = json!({
        "v2abi": V2ABI,
        "engine": p.engine,
        "mode": p.mode,
        "target": env!("V2_TARGET"),
        "command": p.command.map_or(Json::Null, |c| json!(c)),
        "flags": p.flags,
        "prelude": sha256_hex(p.prelude.as_bytes()),
        "source": p.source,
        "ordinal": p.ordinal,
        "headers": p.headers,
    });
    sha256_hex(key.to_string().as_bytes())
}

/// The local headers a C/C++ body includes, each once, in first-include order: every quoted
/// `#include "x"` that resolves against the including file's folder (the body's is the `.v2`
/// folder), then the `.v2` folder, followed recursively. The sha256 of each one's contents.
pub fn local_headers(body: &str, v2_dir: &Path) -> Vec<String> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut hashes = Vec::new();
    walk_includes(body, v2_dir, v2_dir, &mut seen, &mut hashes);
    hashes
}

/// Depth-first, as the preprocessor meets them: a header's own includes before the next line.
fn walk_includes(text: &str, dir: &Path, v2_dir: &Path, seen: &mut Vec<PathBuf>, hashes: &mut Vec<String>) {
    for name in quoted_includes(text) {
        let Some(path) = [dir.join(&name), v2_dir.join(&name)].into_iter().find(|p| p.is_file()) else { continue };
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        let Ok(bytes) = std::fs::read(&path) else { continue };
        hashes.push(sha256_hex(&bytes));
        let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
        walk_includes(&String::from_utf8_lossy(&bytes), &folder, v2_dir, seen, hashes);
    }
}

/// The names of `#include "x"` lines.
fn quoted_includes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let rest = l.trim_start().strip_prefix('#')?.trim_start().strip_prefix("include")?.trim_start();
            let name = rest.strip_prefix('"')?;
            Some(name[..name.find('"')?].to_string())
        })
        .collect()
}

/// Where builds go: `~/.v2/cache/build`, made if missing, or `None` without a usable home
/// folder (18.1), when the caller builds in the run dir and caches nothing.
pub fn root() -> Option<PathBuf> {
    let home = crate::config::home_dir().filter(|h| h.is_dir())?;
    let root = home.join(".v2").join("cache").join("build");
    std::fs::create_dir_all(&root).ok()?;
    Some(root)
}

/// The artifact's file name in an entry: `v2_<k[0..16]>.so` or `prog`.
pub fn artifact_name(k: &str, library: bool) -> String {
    let (lib_ext, exe) = if cfg!(windows) {
        ("dll", ".exe")
    } else if cfg!(target_os = "macos") {
        ("dylib", "")
    } else {
        ("so", "")
    };
    if library {
        format!("v2_{}.{lib_ext}", &k[..16])
    } else {
        format!("prog{exe}")
    }
}

/// Temp folders older than a day, left by builds that never finished: deleted, best effort, at
/// the start of every build.
pub fn sweep(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let day = Duration::from_secs(24 * 3600);
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age > day);
        if old && e.file_name().to_string_lossy().starts_with(".tmp-") {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// A new temp folder for building entry `k` (Unix: 0700).
pub fn temp_dir(root: &Path, k: &str) -> std::io::Result<PathBuf> {
    let nonce = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or_default();
    let dir = root.join(format!(".tmp-{k}-{}-{nonce:08x}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(dir)
}

/// The finished temp folder becomes entry `k`; if another builder's rename came first, theirs is
/// kept and ours deleted. The entry's folder.
pub fn commit(root: &Path, tmp: &Path, k: &str) -> std::io::Result<PathBuf> {
    let entry = root.join(k);
    match std::fs::rename(tmp, &entry) {
        Ok(()) => Ok(entry),
        Err(_) if entry.is_dir() => {
            let _ = std::fs::remove_dir_all(tmp);
            Ok(entry)
        }
        Err(e) => Err(e),
    }
}

/// `v2 cache clean` (19.4): everything under `~/.v2/cache/`, entry by entry, best effort; what
/// can't be deleted (on Windows, a library a running V2 has loaded) is listed. The exit code.
pub fn clean() -> i32 {
    let Some(home) = crate::config::home_dir() else {
        stderrln!("v2: cache clean: there is no home folder (HOME isn't set), so there is no cache");
        return 2;
    };
    let cache = home.join(".v2").join("cache");
    let mut removed = 0usize;
    let mut kept: Vec<String> = Vec::new();
    let mut remove = |path: &Path| {
        let r = if path.is_dir() && !path.is_symlink() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        match r {
            Ok(()) => removed += 1,
            Err(e) => kept.push(format!("{}: {}", path.display(), crate::syntax::span::os_message(&e))),
        }
    };
    let build = cache.join("build");
    for dir in [&build, &cache] {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for e in entries.flatten() {
            if e.path() != build {
                remove(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(&build);
    if kept.is_empty() {
        stdoutln!("v2: cache clean: removed {removed} {} from {}", if removed == 1 { "entry" } else { "entries" }, cache.display());
    } else {
        stdoutln!("v2: cache clean: removed {removed} {} from {}; these could not be removed:", if removed == 1 { "entry" } else { "entries" }, cache.display());
        for k in &kept {
            stdoutln!("  {k}");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts<'a>(source: &'a str, ordinal: u32, headers: &'a [String]) -> KeyParts<'a> {
        KeyParts { engine: "c", mode: "lib", command: None, flags: &[], prelude: "p", source, ordinal, headers }
    }

    #[test]
    fn the_key_covers_each_part() {
        let k = key(&parts("int f(void) { return 1; }", 0, &[]));
        assert_eq!(k.len(), 64);
        assert_eq!(k, key(&parts("int f(void) { return 1; }", 0, &[])));
        assert_ne!(k, key(&parts("int f(void) { return 2; }", 0, &[])));
        assert_ne!(k, key(&parts("int f(void) { return 1; }", 1, &[])));
        assert_ne!(k, key(&parts("int f(void) { return 1; }", 0, &["h".to_string()])));
    }

    #[test]
    fn local_headers_in_first_include_order() {
        let dir = std::env::temp_dir().join(format!("v2-headers-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("inc")).unwrap();
        std::fs::write(dir.join("a.h"), "#include \"inc/b.h\"\nint a;\n").unwrap();
        std::fs::write(dir.join("inc").join("b.h"), "#include \"c.h\"\n").unwrap();
        // c.h: not beside b.h, so found in the .v2 folder.
        std::fs::write(dir.join("c.h"), "int c;\n").unwrap();
        std::fs::write(dir.join("d.h"), "int d;\n").unwrap();
        let body = "#include <stdio.h>\n#include \"a.h\"\n#include \"d.h\"\n#include \"a.h\"\n#include \"missing.h\"\n";
        let want = ["#include \"inc/b.h\"\nint a;\n", "#include \"c.h\"\n", "int c;\n", "int d;\n"].map(|t| sha256_hex(t.as_bytes()));
        assert_eq!(local_headers(body, &dir), want);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
