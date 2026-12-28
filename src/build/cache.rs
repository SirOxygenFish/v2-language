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
pub const V2ABI: u32 = 2;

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
    /// A `@rust` block's crates (15.6): absent from the key when there are none.
    pub crates: &'a [String],
}

/// `hex(sha256(serde_json::to_string(&key)))`: fixed field order, no whitespace.
pub fn key(p: &KeyParts<'_>) -> String {
    let mut key = json!({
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
    if !p.crates.is_empty() {
        key["crates"] = json!(p.crates);
    }
    sha256_hex(key.to_string().as_bytes())
}

/// The sha256 of a `path` crate's files (15.6): every file under `dir` but `target/` and hidden
/// ones, by relative path, each `path NUL contents`.
pub fn folder_hash(dir: &Path) -> String {
    let mut files = Vec::new();
    crate_files(dir, "", &mut files);
    files.sort();
    let mut h = Sha256::new();
    for (rel, p, link) in files {
        h.update(rel.as_bytes());
        h.update([0]);
        // A symlink is hashed as where it points, never followed: a loop must end (15.6).
        match link {
            true => h.update(std::fs::read_link(&p).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default().as_bytes()),
            false => h.update(std::fs::read(&p).unwrap_or_default()),
        }
        h.update([0]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A path crate's files (15.6): every file under `dir` but `target/` and hidden ones, by
/// relative path; a symlink as itself (`true`), never followed.
fn crate_files(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf, bool)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || (rel.is_empty() && name == "target") {
            continue;
        }
        let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_symlink() {
            out.push((r, e.path(), true));
        } else if kind.is_dir() {
            crate_files(&e.path(), &r, out);
        } else {
            out.push((r, e.path(), false));
        }
    }
}

/// A copy of the path crate at `from` in `to`, for one build (15.7): its files (a symlink to a
/// file as that file's contents, one to a folder left out), and its `Cargo.toml`'s own relative
/// `path` dependencies made absolute against `from`.
pub fn copy_crate(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut files = Vec::new();
    crate_files(from, "", &mut files);
    for (rel, p, link) in files {
        if link && !p.is_file() {
            continue;
        }
        let dest = to.join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&p, &dest)?;
    }
    let manifest = to.join("Cargo.toml");
    if let Ok(text) = std::fs::read_to_string(&manifest) {
        if let Ok(mut t) = text.parse::<toml::Table>() {
            absolute_paths(&mut t, from);
            std::fs::write(&manifest, t.to_string())?;
        }
    }
    Ok(())
}

/// Every `path = "…"` of a dependency table in `t` (also under `[target.…]`), made absolute.
fn absolute_paths(t: &mut toml::Table, from: &Path) {
    for (key, v) in t.iter_mut() {
        let toml::Value::Table(inner) = v else { continue };
        if matches!(key.as_str(), "dependencies" | "dev-dependencies" | "build-dependencies") {
            for (_, dep) in inner.iter_mut() {
                if let toml::Value::Table(d) = dep {
                    if let Some(toml::Value::String(p)) = d.get_mut("path") {
                        if Path::new(p.as_str()).is_relative() {
                            *p = from.join(&*p).to_string_lossy().into_owned();
                        }
                    }
                }
            }
        } else if key == "target" {
            for (_, cfg) in inner.iter_mut() {
                if let toml::Value::Table(c) = cfg {
                    absolute_paths(c, from);
                }
            }
        }
    }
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
    let root = folder()?;
    crate::config::private_dir(&root).ok()?;
    Some(root)
}

/// `~/.v2/cache/build`, there or not.
fn folder() -> Option<PathBuf> {
    let home = crate::config::home_dir().filter(|h| h.is_dir())?;
    Some(home.join(".v2").join("cache").join("build"))
}

/// Whether V2 built `file`: it is in the cache or, without one, in the run dir.
pub fn built(file: &Path) -> bool {
    folder().is_some_and(|f| file.starts_with(f)) || crate::config::rundir::run_dir().is_ok_and(|r| file.starts_with(r))
}

/// Why the system neither runs nor loads `file`, which V2 built, when the file system it is on is mounted `noexec`; `None` when it isn't.
/// (The system says `Permission denied`, and of a library `failed to map segment from shared object`.)
pub fn noexec(file: &Path) -> Option<String> {
    let path = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: a NUL-terminated path, and room for the answer.
    let on = unsafe {
        let mut fs: libc::statvfs = std::mem::zeroed();
        libc::statvfs(path.as_ptr(), &mut fs) == 0 && fs.f_flag & libc::ST_NOEXEC != 0
    };
    let (dir, setting) = match folder().filter(|f| file.starts_with(f)) {
        Some(f) => (format!("V2's cache folder {}", crate::syntax::span::shown_path(&f.display().to_string())), "HOME"),
        None => (format!("the temp folder {}", crate::config::rundir::shown(&crate::config::rundir::temp_folder())), "TMPDIR"),
    };
    on.then(|| format!("{dir} doesn't let programs run (its file system is mounted noexec): set {setting} to a folder that does"))
}

/// The artifact's file name in an entry: `v2_<k[0..16]>.so` or `prog`.
pub fn artifact_name(k: &str, library: bool) -> String {
    if library { format!("v2_{}.so", &k[..16]) } else { "prog".into() }
}

const DAY: Duration = Duration::from_secs(24 * 3600);

/// What a cache holds goes when something new comes in and it wasn't used for this long.
const UNUSED: Duration = Duration::from_secs(60 * 24 * 3600);

/// How long ago `path` was last used, or made.
fn age(path: &Path) -> Option<Duration> {
    std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok()?.elapsed().ok()
}

/// Whether `path` wasn't used for `UNUSED`.
pub fn unused(path: &Path) -> bool {
    age(path).is_some_and(|a| a > UNUSED)
}

/// Entry `path` is used now: its time says so, to the day.
pub fn used(path: &Path) {
    if age(path).is_some_and(|a| a > DAY) {
        let _ = std::fs::File::open(path).and_then(|f| f.set_modified(SystemTime::now()));
    }
}

/// Entry `path` is used now, and stays while this process runs: `clear` leaves what is locked.
pub fn hold(path: &Path) {
    used(path);
    if let Ok(f) = std::fs::File::open(path) {
        if f.try_lock_shared().is_ok() {
            std::mem::forget(f);
        }
    }
}

/// At the start of every build, best effort: temp folders older than a day, left by builds that never finished, and
/// the entries that nothing used for `UNUSED`, go.
pub fn sweep(root: &Path) {
    for dir in [root, &root.join("headers")] {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            let left = e.file_name().to_string_lossy().starts_with(".tmp-") && age(&path).is_some_and(|a| a > DAY);
            // (`headers` has the time of its newest file: its files have their own.)
            if left || (unused(&path) && !path.ends_with("headers")) {
                clear(&path);
            }
        }
    }
}

/// `path` out of a cache, unless it is a link that the user made, or in use now: a V2 that runs holds it, or a program in
/// it goes on after the V2 that started it (the packed Python, 23.7).
pub fn clear(path: &Path) {
    let Ok(f) = std::fs::File::open(path) else { return };
    if path.is_symlink() {
        return;
    }
    if f.try_lock().is_err() || runs_from(path) {
        return used(path);
    }
    let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
}

/// Whether a process runs a program in `dir`.
fn runs_from(dir: &Path) -> bool {
    let Ok(dir) = std::fs::canonicalize(dir) else { return false };
    std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|p| std::fs::read_link(p.path().join("exe")).is_ok_and(|exe| exe.starts_with(&dir)))
}

/// A build's temp folder, deleted when this goes (`commit` has renamed a finished one away by then).
pub struct Temp {
    dir: PathBuf,
    pub keep: bool,
}

impl std::ops::Deref for Temp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// A new temp folder for building entry `k` (0700).
pub fn temp_dir(root: &Path, k: &str) -> std::io::Result<Temp> {
    let nonce = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or_default();
    let dir = root.join(format!(".tmp-{k}-{}-{nonce:08x}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(Temp { dir, keep: false })
}

/// The finished temp folder becomes entry `k`; if another builder's rename came first, theirs is
/// kept and ours deleted. An entry without all its `artifacts` (only `build.log` left) is no entry: it
/// is replaced. The entry's folder.
pub fn commit(root: &Path, tmp: &Path, k: &str, artifacts: &[impl AsRef<Path>]) -> std::io::Result<PathBuf> {
    let entry = root.join(k);
    for _ in 0..2 {
        match std::fs::rename(tmp, &entry) {
            Ok(()) => return Ok(entry),
            Err(_) if artifacts.iter().all(|a| entry.join(a).is_file()) => {
                let _ = std::fs::remove_dir_all(tmp);
                return Ok(entry);
            }
            Err(_) if entry.is_dir() => {
                let _ = std::fs::remove_dir_all(&entry);
            }
            Err(e) => return Err(e),
        }
    }
    std::fs::rename(tmp, &entry).map(|()| entry)
}

/// Entry `k`'s artifact, when the cache holds it whole: used now; one cut short goes with its entry, so it
/// is built again (15.8).
pub fn held(root: &Path, k: &str, artifact: &str) -> Option<PathBuf> {
    let entry = root.join(k);
    let path = entry.join(artifact);
    if !elf_complete(&path) {
        let _ = std::fs::remove_dir_all(&entry);
    }
    used(&entry);
    path.is_file().then_some(path)
}

/// Whether an ELF file holds every byte its headers point at: a cached library cut short (a
/// crash or a sync tool mid-write) would make `dlopen` fail with `cannot read file data`, or map
/// pages past the end and die of SIGBUS, and an emptied program would run as an empty script of
/// `/bin/sh` (`execvp`). A file of zeros, which a power cut can leave: `false`. Another that isn't
/// ELF, or not 64-bit little-endian: `true`, and `dlopen` or the kernel says what it is.
pub fn elf_complete(path: &Path) -> bool {
    use std::os::unix::fs::FileExt;
    let Ok(file) = std::fs::File::open(path) else { return true };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut head = [0u8; 64];
    let n = file.read_at(&mut head, 0).unwrap_or(0);
    if head[..n].iter().all(|&b| b == 0) {
        return false;
    }
    if !b"\x7fELF".starts_with(&head[..n.min(4)]) {
        return true;
    }
    if n < 64 {
        return false;
    }
    if head[4] != 2 || head[5] != 1 {
        return true;
    }
    let u16_at = |o: usize| u16::from_le_bytes([head[o], head[o + 1]]) as u64;
    let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().expect("8 bytes"));
    let (phoff, shoff) = (u64_at(&head, 0x20), u64_at(&head, 0x28));
    let (phentsize, phnum, shentsize, shnum) = (u16_at(0x36), u16_at(0x38), u16_at(0x3a), u16_at(0x3c));
    let ends = |off: u64, size: u64| off.checked_add(size).is_some_and(|end| end <= len);
    if !ends(phoff, phentsize * phnum) || !ends(shoff, shentsize * shnum) {
        return false;
    }
    let mut table = vec![0u8; (phentsize * phnum) as usize];
    file.read_exact_at(&mut table, phoff).is_ok()
        && table.chunks(phentsize.max(1) as usize).all(|h| h.len() >= 0x28 && ends(u64_at(h, 8), u64_at(h, 0x20)))
}

/// `v2 cache clean` (19.4): everything under `~/.v2/cache/`, entry by entry, best effort; what
/// can't be deleted is listed. The exit code.
pub fn clean() -> i32 {
    let Some(home) = crate::config::home_dir() else {
        stderrln!("v2: cache clean: there is no home folder (HOME isn't set), so there is no cache");
        return 2;
    };
    let cache = home.join(".v2").join("cache");
    let shown = |path: &Path| crate::syntax::span::shown_path(&path.display().to_string());
    let mut removed = 0usize;
    let mut kept: Vec<String> = Vec::new();
    let mut remove = |path: &Path| {
        let r = if path.is_dir() && !path.is_symlink() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        match r {
            Ok(()) => removed += 1,
            Err(e) => kept.push(format!("{}: {}", shown(path), crate::syntax::span::os_message(&e))),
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
        stdoutln!("v2: cache clean: removed {removed} {} from {}", if removed == 1 { "entry" } else { "entries" }, shown(&cache));
    } else {
        stdoutln!("v2: cache clean: removed {removed} {} from {}; these could not be removed:", if removed == 1 { "entry" } else { "entries" }, shown(&cache));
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
        KeyParts { engine: "c", mode: "lib", command: None, flags: &[], prelude: "p", source, ordinal, headers, crates: &[] }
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
        let dir = crate::testing::temp("headers");
        std::fs::create_dir_all(dir.join("inc")).unwrap();
        std::fs::write(dir.join("a.h"), "#include \"inc/b.h\"\nint a;\n").unwrap();
        std::fs::write(dir.join("inc").join("b.h"), "#include \"c.h\"\n").unwrap();
        // c.h: not beside b.h, so found in the .v2 folder.
        std::fs::write(dir.join("c.h"), "int c;\n").unwrap();
        std::fs::write(dir.join("d.h"), "int d;\n").unwrap();
        let body = "#include <stdio.h>\n#include \"a.h\"\n#include \"d.h\"\n#include \"a.h\"\n#include \"missing.h\"\n";
        let want = ["#include \"inc/b.h\"\nint a;\n", "#include \"c.h\"\n", "int c;\n", "int d;\n"].map(|t| sha256_hex(t.as_bytes()));
        assert_eq!(local_headers(body, &dir), want);
    }

    #[test]
    fn what_nothing_used_for_60_days_goes() {
        let root = crate::testing::temp("sweep");
        let ago = |path: &Path, days: u64| std::fs::File::open(path).unwrap().set_modified(SystemTime::now() - DAY * days as u32).unwrap();
        for (name, days) in [("new", 0), ("59", 59), ("61", 61), ("held", 61), ("locked", 61), ("runs", 61), (".tmp-left", 2), (".tmp-now", 0), ("headers", 61)] {
            std::fs::create_dir(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("prog"), "#!/bin/sh\n").unwrap();
            ago(&root.join(name), days);
        }
        let start = |program: &str, args: &[&Path]| std::process::Command::new(program).args(args).spawn().unwrap();
        // A program in it that goes on, and a folder that the user put elsewhere.
        let sleep = root.join("runs/sleep");
        assert!(start("cp", &["/bin/sleep".as_ref(), &sleep]).wait().unwrap().success());
        let mut running = start(sleep.to_str().unwrap(), &["60".as_ref()]);
        ago(&root.join("runs"), 61);
        std::os::unix::fs::symlink(root.join("new"), root.join("link")).unwrap();
        assert!(start("touch", &["-hd".as_ref(), "61 days ago".as_ref(), &root.join("link")]).wait().unwrap().success());
        ago(&root.join("headers/prog"), 59);
        std::fs::write(root.join("headers/old"), "").unwrap();
        ago(&root.join("headers/old"), 61);
        ago(&root.join("headers"), 61);
        assert!(held(&root, "held", "prog").is_some());
        let lock = std::fs::File::open(root.join("locked")).unwrap();
        lock.try_lock_shared().unwrap();
        sweep(&root);
        let names = |dir: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        assert_eq!(names(&root), [".tmp-now", "59", "headers", "held", "link", "locked", "new", "runs"]);
        assert_eq!(names(&root.join("headers")), ["prog"]);
        // Those in use were used just now.
        drop(lock);
        running.kill().and_then(|()| running.wait()).unwrap();
        sweep(&root);
        assert_eq!(names(&root).len(), 8);
        ago(&root.join("locked"), 61);
        ago(&root.join("runs"), 61);
        sweep(&root);
        assert_eq!(names(&root), [".tmp-now", "59", "headers", "held", "link", "new"]);
    }
}
