//! The private run directory `<run>` (INTERNALS 20.3): created on first need, owner-only, and
//! removed on every exit path (by main, or by the watchdog after an interrupt).

use std::io::{Error, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::sys;

static RUN_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// Its path, if `parallel` copied the program (5.15) before anything needed it: the one that does first, a copy or the run,
/// makes it for all of them.
static FIXED: OnceLock<PathBuf> = OnceLock::new();

/// Fix its path, unless it is made: the program is about to be copied. The run removes what its copies made there.
pub fn fix() {
    if RUN_DIR.get().is_none() && FIXED.get().is_none() {
        if let Ok(dir) = new_path(&temp_folder()) {
            crate::engines::process::set_run_dir(dir.clone());
            let _ = FIXED.set(dir);
        }
    }
}

/// The run dir, created on first need: `v2-{pid}-{32 hex}` in the temp folder.
pub fn run_dir() -> Result<&'static Path, String> {
    match RUN_DIR.get_or_init(create) {
        Ok(p) => Ok(p),
        Err(e) => Err(e.clone()),
    }
}

/// Remove it, if this run made one (6.5's orderly end; the interrupt path removes it too).
pub fn remove() {
    if let Some(dir) = RUN_DIR.get().and_then(|d| d.as_ref().ok()).or(FIXED.get()) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A new file `dir/name` (0600) that holds `text`. `dir`, a folder in the run dir, is made if it is
/// missing (0700). Both modes are set, not left to the umask.
pub fn write_new(dir: &Path, name: &str, text: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => std::fs::set_permissions(dir, PermissionsExt::from_mode(0o700))?,
    }
    let path = dir.join(name);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    f.set_permissions(PermissionsExt::from_mode(0o600))?;
    f.write_all(text.as_bytes())?;
    Ok(path)
}

/// The folder `TMPDIR` names, absolute, as programs that run in other folders get it and paths in
/// it; `None` when it is unset or empty.
pub fn tmpdir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("TMPDIR").filter(|x| !x.is_empty())?);
    Some(std::path::absolute(&dir).unwrap_or(dir))
}

pub fn temp_folder() -> PathBuf {
    tmpdir().unwrap_or_else(|| "/tmp".into())
}

/// What is wrong with the temp folder blocks need, and what to do (20.3): `None` when it is a
/// folder. Doctor says it too (19.2).
pub fn temp_problem() -> Option<String> {
    let base = temp_folder();
    if base.is_dir() {
        return None;
    }
    let what = if base.exists() { "isn't a folder" } else { "doesn't exist" };
    let shown = shown(&base);
    Some(match tmpdir().is_some() {
        true => format!("TMPDIR names {shown}, which {what}: blocks can't run until it names a folder you can write to"),
        false => format!("the temp folder {shown} {what}: blocks can't run until it does"),
    })
}

/// The temp folder as messages show it: without a slash at its end.
pub fn shown(base: &Path) -> String {
    let text = base.display().to_string();
    match text.trim_end_matches('/') {
        "" => text,
        trimmed => trimmed.to_string(),
    }
}

fn create() -> Result<PathBuf, String> {
    let base = temp_folder();
    let fail = |e: Option<&Error>| {
        let why = e.map_or_else(String::new, |e| format!(": {}", crate::syntax::span::os_message(e)));
        // A folder made but not private: its file system has no owner and mode to set.
        let shared = e.is_some_and(|e| e.to_string().contains(NOT_PRIVATE));
        let next = match (temp_problem(), tmpdir().is_some()) {
            (Some(problem), _) => format!("; {problem}"),
            (None, true) if shared => "; set TMPDIR to a folder on the computer's own file system, such as /tmp".to_string(),
            (None, true) => "; TMPDIR must name a folder you can write to".to_string(),
            (None, false) => String::new(),
        };
        format!("cannot create a private temp folder in {}{why}{next}", shown(&base))
    };
    if let Some(dir) = FIXED.get() {
        // (Another copy of the program may have made it.)
        let made = make_private(dir).or_else(|e| if e.kind() == ErrorKind::AlreadyExists { check_private(dir) } else { Err(e) });
        return made.map(|()| dir.clone()).map_err(|e| fail(Some(&e)));
    }
    for _ in 0..8 {
        let dir = new_path(&base).map_err(|e| fail(Some(&e)))?;
        match make_private(&dir) {
            Ok(()) => {
                crate::engines::process::set_run_dir(dir.clone());
                sweep_stale(&base);
                return Ok(dir);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(fail(Some(&e))),
        }
    }
    Err(fail(None))
}

/// A path for one in `base`, which nobody can know before it is made.
fn new_path(base: &Path) -> std::io::Result<PathBuf> {
    let name: String = sys::random16()?.iter().map(|b| format!("{b:02x}")).collect();
    Ok(base.join(format!("v2-{}-{name}", std::process::id())))
}

/// The run dirs that runs killed outright (SIGKILL) left in `base`: a real folder of this user's
/// named `v2-{pid}-{32 hex}`, whose pid isn't running, is removed, best effort (20.3). A live pid
/// keeps its folder. A folder changed within `MARGIN` stays whatever its pid says: a run that is
/// starting may have just made it.
fn sweep_stale(base: &Path) {
    let me = std::process::id();
    let now = SystemTime::now();
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix("v2-")) else { continue };
        let Some((pid, hex)) = rest.split_once('-') else { continue };
        let Ok(pid) = pid.parse::<u32>() else { continue };
        if pid == me || hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        let Ok(m) = std::fs::symlink_metadata(&path) else { continue };
        if !m.is_dir() || !owned_by_me(&m) || young(m.modified().ok(), now) || running(pid) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// How long a folder stays untouched before the sweep may remove it (20.3).
const MARGIN: Duration = Duration::from_secs(5);

/// Whether a folder last changed at `changed` is too new to remove (a time to come is too).
fn young(changed: Option<SystemTime>, now: SystemTime) -> bool {
    changed.is_some_and(|t| !matches!(now.duration_since(t), Ok(age) if age >= MARGIN))
}

fn running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    // Signal 0 only checks; EPERM means it exists under another user.
    match sys::kill(pid, 0) {
        Ok(()) => true,
        Err(e) => e.raw_os_error() == Some(libc::EPERM),
    }
}

fn owned_by_me(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.uid() == sys::effective_user()
}

/// Why a folder that was made isn't private: what a Windows drive in WSL, a FAT drive or some
/// network shares do, which show every folder as everyone's.
const NOT_PRIVATE: &str = "its file system can't keep a folder private (a Windows drive in WSL, a FAT or network drive)";

/// `mkdir` with mode 0700, `chmod` 0700 (the umask may have cleared owner bits), then
/// `lstat` must show a real directory of the effective user with exactly that mode (20.3). A
/// folder that fails is removed again.
fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    check_private(dir).inspect_err(|_| {
        let _ = std::fs::remove_dir(dir);
    })
}

/// `make_private`'s two steps after `mkdir`.
fn check_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let m = std::fs::symlink_metadata(dir)?;
    if !m.is_dir() || !owned_by_me(&m) || m.permissions().mode() & 0o777 != 0o700 {
        return Err(Error::other(NOT_PRIVATE));
    }
    Ok(())
}

#[cfg(test)]
#[allow(unsafe_code)] // the tests' own system calls
mod tests {
    use super::*;

    #[test]
    fn run_dirs_of_killed_runs_are_swept() {
        // 20.3: what a run killed outright left is removed by the next run that makes a run dir;
        // a live pid's folder, one changed within MARGIN, and anything else, stay.
        let base = crate::testing::temp("sweep");
        // A pid that has ended: a child that ran and was waited for.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap()).arg("--list").stdout(std::process::Stdio::null()).spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let hex = "0123456789abcdef0123456789abcdef";
        let stale = base.join(format!("v2-{dead}-{hex}"));
        let fresh = base.join(format!("v2-{dead}-{}", "f".repeat(32)));
        let live = base.join(format!("v2-{}-{hex}", std::process::id()));
        let other = base.join(format!("v2-{dead}-not-hex"));
        for d in [&stale, &fresh, &live, &other] {
            std::fs::create_dir_all(d.join("adapters")).unwrap();
            std::fs::write(d.join("adapters").join("py.py"), "x").unwrap();
        }
        for d in [&stale, &live, &other] {
            backdate(d);
        }
        assert!(!running(dead) && running(std::process::id()));
        sweep_stale(&base);
        assert!(!stale.exists(), "the killed run's folder goes");
        assert!(fresh.exists(), "a folder changed within MARGIN stays");
        assert!(live.exists() && other.exists(), "a running pid's folder and other names stay");
    }

    #[test]
    fn a_folder_made_as_its_run_starts_is_kept() {
        // 20.3: a folder is young within MARGIN, and so is one with a time to come.
        let now = SystemTime::now();
        assert!(young(Some(now - Duration::from_millis(3)), now) && young(Some(now + Duration::from_secs(1)), now));
        assert!(!young(Some(now - Duration::from_secs(60)), now) && !young(None, now));
    }

    /// Set a folder's last change an hour back.
    fn backdate(dir: &Path) {
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        let mut open = std::fs::OpenOptions::new();
        open.read(true);
        let times = std::fs::FileTimes::new().set_modified(hour_ago);
        open.open(dir).unwrap().set_times(times).unwrap();
    }

    #[test]
    fn the_run_dir_is_private_named_and_removed() {
        let dir = run_dir().expect("a run dir").to_path_buf();
        assert_eq!(run_dir().unwrap(), dir, "created once");
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let prefix = format!("v2-{}-", std::process::id());
        assert!(name.starts_with(&prefix), "{name}");
        let hex = &name[prefix.len()..];
        assert!(hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let m = std::fs::symlink_metadata(&dir).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o700);
        assert_eq!(m.uid(), sys::effective_user());
        std::fs::write(dir.join("file"), "x").unwrap();
        remove();
        assert!(!dir.exists());
    }

    #[test]
    fn a_umask_does_not_change_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        // The umask is process-wide, so the test binary re-runs itself to set one.
        if std::env::var_os("V2_UMASK_CHILD").is_some() {
            // SAFETY: a plain call; this process runs only this test.
            unsafe { libc::umask(0o277) };
            let dir = run_dir().expect("a private run dir despite the umask");
            let mode = std::fs::symlink_metadata(dir).unwrap().permissions().mode() & 0o777;
            remove();
            println!("\nmode {mode:o}");
            std::process::exit(0);
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "config::rundir::tests::a_umask_does_not_change_the_mode", "--nocapture", "--test-threads=1"])
            .env("V2_UMASK_CHILD", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("mode 700"), "{text}{}", String::from_utf8_lossy(&out.stderr));
    }

}
