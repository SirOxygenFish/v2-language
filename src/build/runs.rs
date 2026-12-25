//! Scripts that run as their built programs (INTERNALS 23.5): `v2 app.v2` for a script that
//! `v2 build` can build (no block, `import` from a block or package, `extern` or engine builtin,
//! in it or a file it imports) runs the program built from it when there is one for its files as
//! they are now, and otherwise runs the script and, when that took a while, builds the program in
//! the background for the next start. The program is built from the same files, from the same
//! folder, so its messages name them as the run does; `script_dir()` is each file's folder, as in
//! the run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::runtime::module::Parsed;
use crate::syntax::ast::Stmt;
use crate::syntax::span::{FileId, SourceMap};

/// A run that took at least this long gets its program built for the next start.
pub const WORTH_BUILDING: Duration = Duration::from_millis(50);
/// A build whose lock is older than this was killed: another may start.
const STALE_LOCK: Duration = Duration::from_secs(600);
/// Programs not run for this long go when another is built.
const UNUSED: Duration = Duration::from_secs(30 * 24 * 3600);
/// The variable a `v2 build` started by a run reads: where the program goes (and that it is
/// one for a run: `script_dir()` each file's folder).
pub const FOR_RUN: &str = "V2_BUILD_FOR_RUN";

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Off,
    Later,
    Now,
}

/// Release builds build later; debug builds only under `V2_TEST_BUILT_RUN` (22.2): `now` builds
/// before the run and runs the program, anything else as a release build does.
fn mode() -> Mode {
    if !cfg!(debug_assertions) {
        return Mode::Later;
    }
    match std::env::var_os("V2_TEST_BUILT_RUN") {
        Some(v) if v == "now" => Mode::Now,
        Some(_) => Mode::Later,
        None => Mode::Off,
    }
}

/// A script's program in the cache: where it is (or goes) and how to build it.
pub struct Cached {
    mode: Mode,
    /// The script as named on the command line, and the folder the run started in.
    path: String,
    cwd: PathBuf,
    /// `~/.v2/cache/run/<script>-<files>`; its build's lock and failure next to it.
    exe: PathBuf,
}

/// The script's cache entry, when it can have a program: one `v2 build` would build, that names
/// no engine builtin, whose imports all loaded when the run started (a run looks again for one
/// that didn't when the import runs; a program can't). `None` in debug builds without
/// `V2_TEST_BUILT_RUN`.
pub fn find(path: &str, sm: &SourceMap, entry: FileId, program: &[Stmt], parsed: &HashMap<PathBuf, Parsed>) -> Option<Cached> {
    let mode = mode();
    if mode == Mode::Off {
        return None;
    }
    // A Python or JS file given to V2 gets a note after its errors that a program can't give.
    if crate::cli::foreign_file_note(path).is_some() {
        return None;
    }
    let entry_path = &sm.file(entry).path;
    let programs = std::iter::once((entry, program)).chain(parsed.values().filter_map(|p| match p {
        Parsed::Ok { file, program } => Some((*file, &program[..])),
        Parsed::Failed(_) => None,
    }));
    for (file, p) in programs {
        if super::program::has_block(p) {
            return None;
        }
        let loaded = |spec: &str| crate::runtime::module::locate(sm, file, spec).is_ok_and(|at| parsed.contains_key(&at) || &at == entry_path);
        if !crate::runtime::module::import_sites(p).iter().all(|(spec, _)| loaded(spec)) {
            return None;
        }
    }
    let cwd = std::env::current_dir().ok()?;
    let dir = crate::config::home_dir().filter(|h| h.is_dir())?.join(".v2").join("cache").join("run");
    crate::config::private_dir(&dir).ok()?;
    Some(Cached { mode, path: path.to_string(), cwd, exe: dir.join(name(sm, entry)?) })
}

/// The program's name in the cache, `<script>-<files>`: the script, a SHA-256 of the folder the
/// run started in and its real path; the files, one of this `v2` (another build of V2 has other
/// code), that folder (messages name files relative to it) and every file loaded, with its real
/// path, shown name and text. A run and the build it starts each make it from what they read.
pub fn name(sm: &SourceMap, entry: FileId) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let exe_self = std::env::current_exe().ok()?;
    let meta = std::fs::metadata(&exe_self).ok()?;
    let since = meta.modified().ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).unwrap_or_default();
    let mut what = Vec::new();
    what.extend_from_slice(format!("v2 run 1\0{}\0{}\0{}\0{}\0", exe_self.display(), meta.len(), since.as_nanos(), cwd.display()).as_bytes());
    for f in sm.files() {
        what.extend_from_slice(f.path.to_string_lossy().as_bytes());
        what.push(0);
        what.extend_from_slice(f.display.as_bytes());
        what.push(0);
        what.extend_from_slice(f.text.as_bytes());
        what.push(0);
    }
    let files = super::cache::sha256_hex(&what);
    let script = super::cache::sha256_hex(format!("{}\0{}", cwd.display(), sm.file(entry).path.display()).as_bytes());
    Some(format!("{}-{}", &script[..16], &files[..16]))
}

impl Cached {
    fn with(&self, ext: &str) -> PathBuf {
        let mut p = self.exe.clone().into_os_string();
        p.push(ext);
        PathBuf::from(p)
    }

    /// The program in place of this process, when there is one (under `V2_TEST_BUILT_RUN=now`,
    /// built first); returns when there is none or it can't start.
    pub fn run_built(&self, args: &[String]) {
        use std::os::unix::process::CommandExt;
        if !self.exe.is_file() && (self.mode != Mode::Now || !self.build(true)) {
            return;
        }
        // Only a program of the user's (the folder is owner-only, but one made under another umask
        // by an older V2 may hold another user's): else the script runs as it is.
        use std::os::unix::fs::MetadataExt;
        if !std::fs::symlink_metadata(&self.exe).is_ok_and(|m| m.is_file() && m.uid() == crate::config::user_id()) {
            return;
        }
        // Cut short (15.8): the script runs, and builds it again.
        if !super::cache::elf_complete(&self.exe) {
            let _ = std::fs::remove_file(&self.exe);
            return;
        }
        // Used now: not one of the old ones a build clears out.
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&self.exe) {
            let _ = f.set_modified(SystemTime::now());
        }
        let _ = std::process::Command::new(&self.exe).args(args).exec();
    }

    /// After a run that took `WORTH_BUILDING`: the program built in the background.
    pub fn build_later(&self) {
        if self.mode == Mode::Later && !self.exe.is_file() {
            self.build(false);
        }
    }

    fn build(&self, wait: bool) -> bool {
        use std::os::unix::process::CommandExt;
        if self.with(".failed").exists() {
            return false;
        }
        let lock = self.with(".lock");
        let take = || std::fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_ok();
        if !take() {
            let stale = std::fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STALE_LOCK);
            if !stale || std::fs::remove_file(&lock).is_err() || !take() {
                return false;
            }
        }
        let Ok(me) = std::env::current_exe() else {
            let _ = std::fs::remove_file(&lock);
            return false;
        };
        let mut cmd = std::process::Command::new(me);
        cmd.arg("build").arg(&self.path).current_dir(&self.cwd).env(FOR_RUN, &self.exe);
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        // SAFETY: setsid and setpriority are async-signal-safe and touch only the child.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(mut child) => !wait || child.wait().is_ok_and(|s| s.success()),
            Err(_) => {
                let _ = std::fs::remove_file(&lock);
                false
            }
        }
    }
}

/// In a `v2 build` a run started: where the program goes.
pub fn for_run() -> Option<PathBuf> {
    std::env::var_os(FOR_RUN).map(PathBuf::from)
}

/// A build a run started that found its files changed since: no program, and no mark.
pub const CHANGED: i32 = 4;

/// The end of such a build (its exit code): its lock gone; after a failure, a mark so no run
/// tries again; after a success, the script's older programs gone, and programs not run for
/// `UNUSED`.
pub fn finished(exe: &Path, code: i32) {
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let with = |ext: &str| exe.with_file_name(format!("{name}{ext}"));
    if code != 0 && code != CHANGED {
        let _ = std::fs::write(with(".failed"), b"");
    } else if let (0, Some(dir), Some((script, _))) = (code, exe.parent(), name.split_once('-')) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let other = e.file_name().to_string_lossy().into_owned();
            if other == name || other.ends_with(".lock") {
                continue;
            }
            let old = other.starts_with(&format!("{script}-")) || e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > UNUSED);
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let _ = std::fs::remove_file(with(".lock"));
}
