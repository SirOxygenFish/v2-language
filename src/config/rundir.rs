//! The private run directory `<run>` (INTERNALS 20.3): created on first need, owner-only, and
//! removed on every exit path (by main, or by the watchdog after an interrupt).

#![allow(dead_code)] // the adapters are its first content (roadmap 1.4)

use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

static RUN_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The run dir, created on first need: `temp_dir()/v2-{pid}-{32 hex}`.
pub fn run_dir() -> Result<&'static Path, String> {
    match RUN_DIR.get_or_init(create) {
        Ok(p) => Ok(p),
        Err(e) => Err(e.clone()),
    }
}

/// Remove it, if this run made one (6.5's orderly end; the interrupt path removes it too).
pub fn remove() {
    if let Some(Ok(dir)) = RUN_DIR.get() {
        crate::engines::process::remove_run_dir(dir);
    }
}

/// The variable the temp folder comes from, as the OS reads them: `TMP`, then `TEMP` on Windows,
/// `TMPDIR` elsewhere; `None` when it is the system's default.
fn temp_variable() -> Option<&'static str> {
    let set = |v: &str| std::env::var_os(v).is_some_and(|x| !x.is_empty());
    set("TMPDIR").then_some("TMPDIR")
}

/// What is wrong with the temp folder blocks need, and what to do (20.3): `None` when it is a
/// folder. Doctor says it too (19.2).
pub fn temp_problem() -> Option<String> {
    let base = std::env::temp_dir();
    if base.is_dir() {
        return None;
    }
    let what = if base.exists() { "isn't a folder" } else { "doesn't exist" };
    let shown = shown(&base);
    Some(match temp_variable() {
        Some(var) => format!("{var} names {shown}, which {what}: blocks can't run until it names a folder you can write to"),
        None => format!("the temp folder {shown} {what}: blocks can't run until it does"),
    })
}


/// The temp folder as messages show it: without the separator Windows ends it with.
fn shown(base: &Path) -> String {
    let text = base.display().to_string();
    match text.trim_end_matches(['\\', '/']) {
        "" => text,
        trimmed => trimmed.to_string(),
    }
}







fn create() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let fail = |e: Option<&Error>| {
        let why = e.map_or_else(String::new, |e| format!(": {}", crate::syntax::span::os_message(e)));
        // A folder made but not private: its file system has no owner and mode to set.
        let shared = e.is_some_and(|e| e.to_string().contains(NOT_PRIVATE));
        let next = match (temp_problem(), temp_variable()) {
            (Some(problem), _) => format!("; {problem}"),
            (None, Some(var)) if shared => format!("; set {var} to a folder on the computer's own file system, such as /tmp"),
            (None, Some(var)) => format!("; {var} must name a folder you can write to"),
            (None, None) => String::new(),
        };
        format!("cannot create a private temp folder in {}{why}{next}", shown(&base))
    };
    for _ in 0..8 {
        let bytes = random16().map_err(|e| fail(Some(&e)))?;
        let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = base.join(format!("v2-{}-{name}", std::process::id()));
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

/// The run dirs that runs killed outright (SIGKILL, Task Manager) left in `base`: a real folder
/// named `v2-{pid}-{32 hex}` (on POSIX this user's), whose pid isn't running, is removed, best
/// effort (20.3). A live pid keeps its folder, except on Windows, which reuses pids soon: there a
/// process that started clearly after the folder was made isn't the run that made it. A folder
/// changed within `MARGIN` stays whatever its pid says: a run that is starting may have just made it.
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
        if !m.is_dir() || !owned_by_me(&m) || young(m.modified().ok(), now) || owner_running(pid, &m) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// How far apart a folder's time and a process's start must be to say which came first, and how
/// long a folder stays untouched before the sweep may remove it (20.3). A run makes its folder a
/// few ms after it starts, and file times are coarser than that (NTFS takes the clock's last tick,
/// up to 16 ms old), so a run's folder can look older than the run.
const MARGIN: Duration = Duration::from_secs(5);

/// Whether a folder last changed at `changed` is too new to remove (a time to come is too).
fn young(changed: Option<SystemTime>, now: SystemTime) -> bool {
    changed.is_some_and(|t| !matches!(now.duration_since(t), Ok(age) if age >= MARGIN))
}

/// Whether the run that made the folder `m` describes may still be running (20.3).
#[cfg(unix)]
fn owner_running(pid: u32, _: &std::fs::Metadata) -> bool {
    running(pid)
}




#[cfg(unix)]
fn running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    // SAFETY: signal 0 only checks; EPERM means it exists under another user.
    unsafe { libc::kill(pid, 0) == 0 || Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}


#[cfg(unix)]
fn owned_by_me(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: a plain query.
    m.uid() == unsafe { libc::geteuid() }
}


/// Why a folder that was made isn't private: what a Windows drive in WSL, a FAT drive or some
/// network shares do, which show every folder as everyone's.
const NOT_PRIVATE: &str = "its file system can't keep a folder private (a Windows drive in WSL, a FAT or network drive)";

/// POSIX: `mkdir` with mode 0700, `chmod` 0700 (the umask may have cleared owner bits), then
/// `lstat` must show a real directory of the effective user with exactly that mode (20.3). A
/// folder that fails is removed again.
#[cfg(unix)]
fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    let check = || -> std::io::Result<()> {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let m = std::fs::symlink_metadata(dir)?;
        // SAFETY: a plain query.
        let euid = unsafe { libc::geteuid() };
        if !m.is_dir() || m.uid() != euid || m.permissions().mode() & 0o777 != 0o700 {
            return Err(Error::other(NOT_PRIVATE));
        }
        Ok(())
    };
    check().inspect_err(|_| {
        let _ = std::fs::remove_dir(dir);
    })
}

#[cfg(unix)]
fn random16() -> std::io::Result<[u8; 16]> {
    let mut b = [0u8; 16];
    // SAFETY: a 16-byte buffer.
    if unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) } != 0 {
        return Err(Error::last_os_error());
    }
    Ok(b)
}




#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_dirs_of_killed_runs_are_swept() {
        // 20.3: what a run killed outright left is removed by the next run that makes a run dir;
        // a live pid's folder, one changed within MARGIN, and anything else, stay.
        let base = std::env::temp_dir().join(format!("v2sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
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
            backdate(d, false);
        }
        assert!(!running(dead) && running(std::process::id()));
        sweep_stale(&base);
        assert!(!stale.exists(), "the killed run's folder goes");
        assert!(fresh.exists(), "a folder changed within MARGIN stays");
        assert!(live.exists() && other.exists(), "a running pid's folder and other names stay");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_folder_made_as_its_run_starts_is_kept() {
        // 20.3 (round 20): runs started together removed each other's folders, as a folder made
        // a few ms after its run started can look older than the run. Only a process that started
        // more than MARGIN after the folder has its pid again; a folder is young within MARGIN.
        let now = SystemTime::now();
        assert!(young(Some(now - Duration::from_millis(3)), now) && young(Some(now + Duration::from_secs(1)), now));
        assert!(!young(Some(now - Duration::from_secs(60)), now) && !young(None, now));
    }

    /// Set a folder's last change an hour back, and on Windows with `created` its creation too.
    fn backdate(dir: &Path, created: bool) {
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        let mut open = std::fs::OpenOptions::new();
        #[cfg(unix)]
        open.read(true);
        let times = std::fs::FileTimes::new().set_modified(hour_ago);
        #[cfg(unix)]
        let _ = created;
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let m = std::fs::symlink_metadata(&dir).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o700);
            assert_eq!(m.uid(), unsafe { libc::geteuid() });
        }
        std::fs::write(dir.join("file"), "x").unwrap();
        remove();
        assert!(!dir.exists());
    }


    #[cfg(unix)]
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
