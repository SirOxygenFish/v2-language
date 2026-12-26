//! What `v2 build --pack` puts in a program beside its code, and the packed program's use of it
//! (INTERNALS 23.7): the files its languages used in a trial run (`trial.rs`), each under its own
//! path. They stand compressed between `v2`'s image and the payload, whose entry `packed` lists them. At its
//! start the program copies them into a folder once, and its languages start from there, with the
//! copy of the project's folder as the script's.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use indexmap::{IndexMap, IndexSet};

use super::carried::{pack, sum_on, unpack, SUM_START};
use super::lz4;
use super::packlist::{clean, quoted, List, New, BY, PROJECT};
use super::trial::{is_library, Trial, BLOCK, EXEC};
use crate::config::{Config, ConfigSource};
use crate::engines::process::spawn_helper;
use crate::engines::resolve::{Origin, ResolvedEngine};
use crate::engines::spec::{EngineSpec, Version};
use crate::runtime::error::ErrorValue;
use crate::syntax::span::shown_path;

/// `v2 build --pack[=LANGS] FILE -- ARGS`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ask {
    /// The languages named, as written; none: every one the trial run starts.
    pub langs: Vec<String>,
    /// The trial run's arguments.
    pub args: Vec<String>,
}

// -- what goes in ----------------------------------------------------------------------------------

/// One thing at one path of the copy.
#[derive(Debug, PartialEq)]
enum Item {
    File(From),
    /// Its target, from the link's own folder.
    Link(PathBuf),
    Folder,
}

#[derive(Debug, PartialEq)]
enum From {
    Path(PathBuf),
    Text(Vec<u8>),
}

/// What a trial run's files came down to.
#[derive(Default)]
pub struct Chosen {
    items: IndexMap<PathBuf, Item>,
    /// Each packed language: its version and command, whose first word is the program's path.
    langs: Vec<(String, Option<Version>, Vec<OsString>)>,
    script: PathBuf,
    /// The lines `v2 build` prints.
    pub report: String,
    /// What the list beside the script gets.
    pub new: Vec<New>,
}

impl Chosen {
    /// Whether there is anything for the program to unpack.
    pub fn any(&self) -> bool {
        !self.items.is_empty()
    }
}

/// The program V2 would start for a language now, and its version, as far as it finds them.
pub type Now = (Option<PathBuf>, Option<Version>);

/// A file named for one language.
struct Named {
    /// Opened or run, not only asked about.
    opened: bool,
    /// The list has it: it goes in whatever this run did with it.
    listed: bool,
    /// Its language is packed, on the program that used it.
    taken: bool,
    /// This run used it, and no line that counts for the language has it.
    new: bool,
}

/// A file's real path; every link on the way goes into `links`, at its own real place.
fn real_path(path: &Path, links: &mut Vec<(PathBuf, PathBuf)>) -> Option<PathBuf> {
    let mut left: Vec<OsString> = Vec::new();
    let push = |left: &mut Vec<OsString>, p: &Path| {
        left.extend(p.components().rev().filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_os_string()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        }));
    };
    push(&mut left, path);
    let (mut at, mut hops) = (PathBuf::from("/"), 0);
    while let Some(part) = left.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        if std::fs::symlink_metadata(&next).ok()?.is_symlink() {
            hops += 1;
            let target = std::fs::read_link(&next).ok().filter(|_| hops <= 40)?;
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            push(&mut left, &target);
            links.push((next, target));
        } else {
            at = next;
        }
    }
    Some(at)
}

/// The name that says where `path` is: `..` in a name may lead out of the folder its text begins
/// with. The same name without it when that is the same file, else the real path.
fn place(path: &Path) -> PathBuf {
    let real = |p: &Path| real_path(p, &mut Vec::new());
    let name = clean(path);
    if name.as_path() == path {
        return name;
    }
    let its = real(path);
    if real(&name) == its { name } else { its.unwrap_or(name) }
}

/// `target`, absolute, as a link in the folder of `link` names it.
fn relative_link(link: &Path, target: &Path) -> PathBuf {
    let depth = link.components().count().saturating_sub(2);
    std::iter::repeat_n("..", depth).collect::<PathBuf>().join(target.strip_prefix("/").unwrap_or(target))
}

/// Where systems install programs and libraries, and nobody keeps data.
const SYSTEM: [&str; 9] = ["/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin", "/opt", "/nix/store", "/gnu/store"];
/// In them, what belongs to the machine: read at fixed places, wherever the program is.
const MACHINE: [&str; 5] = ["/usr/share/zoneinfo", "/usr/lib/locale", "/usr/share/locale", "/usr/lib/gconv", "/usr/lib/x86_64-linux-gnu/gconv"];
/// Libraries that only work with the machine's own loader or driver: glibc's, and NVIDIA's.
const OWN_LIBS: [&str; 17] = [
    "ld-linux-", "libc.so", "libm.so", "libpthread.so", "libdl.so", "librt.so", "libresolv.so", "libutil.so", "libanl.so", "libnss_", "libnsl.so", "libBrokenLocale.so", "libthread_db.so", "libmvec.so", "libc_malloc_debug.so",
    "libcuda", "libnvidia",
];

fn under(path: &Path, folders: &[&str]) -> bool {
    folders.iter().any(|f| path.starts_with(f))
}

fn name_of(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

/// The folders a program at `path` is installed in: `../` of its `bin`, else its own folder, for
/// its name and each file its links lead to. A folder that holds more than one program's files
/// (the home folder, `~/.local`) isn't one.
fn installed_in(path: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut links = Vec::new();
    let real = real_path(path, &mut links);
    let names = std::iter::once(path.to_path_buf()).chain(links.into_iter().map(|(l, _)| l)).chain(real);
    let folder = |p: PathBuf| {
        let own = p.parent()?;
        let f = if own.ends_with("bin") { own.parent()? } else { own };
        // By its real path: the home folder may be reached through a link.
        let real = std::fs::canonicalize(f).unwrap_or_else(|_| f.to_path_buf());
        let shared = real.parent().is_none() || home.is_some_and(|h| h.starts_with(&real) || real == h.join(".local"));
        (!shared).then(|| f.to_path_buf())
    };
    names.filter_map(folder).collect()
}

/// `n` files as text.
fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// Files of one folder as the report names them: each at its top, each folder there with its count.
#[derive(Default)]
struct Names {
    tops: BTreeMap<String, usize>,
    size: u64,
}

impl Names {
    fn add(&mut self, rel: &Path, size: u64) {
        let mut parts = rel.components();
        let top = parts.next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
        *self.tops.entry(if parts.next().is_some() { format!("{top}/") } else { top }).or_default() += 1;
        self.size += size;
    }

    fn text(&self) -> String {
        let names: Vec<String> = self.tops.iter().map(|(name, &n)| if name.ends_with('/') { format!("{name} ({})", files(n)) } else { name.clone() }).collect();
        names.join(", ")
    }

    /// The names, then what they are: `one` file, or `more`.
    fn say(&self, one: &str, more: &str) -> String {
        format!("{}: {}", self.text(), if self.tops.values().sum::<usize>() == 1 { one } else { more })
    }
}

/// `path` with the links of its folder resolved, and not itself: a version manager's link for one
/// shell (fnm's) is gone in the next, while a venv's `python` must keep its name.
fn at_real_folder(path: &Path) -> Option<PathBuf> {
    Some(std::fs::canonicalize(path.parent()?).ok()?.join(path.file_name()?))
}

/// All that a folder holds, by name, without a project's `__pycache__`; also what a link in it to
/// a folder holds, once, unless `folder` is in that one. A folder that can't be read is in `closed`.
fn all_in(folder: &Path, project: &Path, closed: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let (mut all, mut left) = (Vec::new(), vec![folder.to_path_buf()]);
    let top = std::fs::canonicalize(folder).unwrap_or_default();
    let mut seen = HashSet::from([top.clone()]);
    while let Some(dir) = left.pop() {
        let Ok(here) = std::fs::read_dir(&dir) else {
            closed.push(dir);
            continue;
        };
        let mut here: Vec<_> = here.flatten().collect();
        here.sort_by_key(std::fs::DirEntry::file_name);
        for e in here.into_iter().filter(|e| e.file_name() != "__pycache__" || !dir.starts_with(project)) {
            if e.path().is_dir() && std::fs::canonicalize(e.path()).is_ok_and(|r| !top.starts_with(&r) && seen.insert(r)) {
                left.push(e.path());
            }
            all.push(e.path());
        }
    }
    all
}

/// The folder that a project's file outside the project is named by: what the link that leads
/// out of the project points to, else its own.
fn led_to(path: &Path, real: &Path, links: &[(PathBuf, PathBuf)]) -> PathBuf {
    let rest = links.iter().rev().filter_map(|(l, _)| path.strip_prefix(l).ok()).find(|r| *r != Path::new("") && real.ends_with(r));
    real.ancestors().nth(rest.map_or(1, |r| r.components().count())).unwrap_or(real).to_path_buf()
}

/// The first of `names`, and how many more there are.
fn first_of(names: &[String]) -> String {
    format!("{}{}", names[0], if names.len() == 1 { String::new() } else { format!(" and {} more", names.len() - 1) })
}

/// The files of `trial` and of `list`, the runs before it, that go into the program. `needs`: the program's languages that run
/// with a program of their own, by id. `chosen`: those of `--pack=…`, else all. `Err`: a line that
/// says why nothing is packed.
#[allow(clippy::too_many_arguments)]
pub fn choose(trial: &Trial, list: &List, needs: &IndexSet<String>, chosen: &IndexSet<String>, ask: &Ask, script: &Path, cfg: &Config, now: impl Fn(&str) -> Now) -> Result<Chosen, String> {
    let home = crate::config::home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let project = std::fs::canonicalize(&cfg.root).unwrap_or_else(|_| cfg.root.clone());
    // A script in the home folder itself: what is hidden there (settings, keys) isn't its own.
    let hidden = |p: &Path| {
        let Some(h) = home.as_deref().filter(|h| h.starts_with(&project)) else { return false };
        p.strip_prefix(h).ok().and_then(|r| r.components().next()).is_some_and(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    };
    let in_project = |p: &Path| p.starts_with(&project) && !hidden(p);
    let in_venv = |p: &Path| p.ancestors().take_while(|a| a.starts_with(&project)).any(|a| a.join("pyvenv.cfg").is_file());
    let cwd = std::env::current_dir().unwrap_or_default();
    // What ARGS name, `--conf=x.ini` too: the program's input, a folder with all in it. Not a
    // folder the script itself is in, as `.` may be.
    let real_script = std::fs::canonicalize(script).unwrap_or_else(|_| script.to_path_buf());
    let words = ask.args.iter().flat_map(|a| [Some(&**a), a.split_once('=').map(|(_, v)| v)]).flatten().filter(|w| !w.is_empty());
    let inputs: HashSet<PathBuf> = words.filter_map(|a| std::fs::canonicalize(cwd.join(a)).ok()).filter(|p| !real_script.starts_with(p)).collect();
    // Written, or put there under this name, since the trial run started: by whom doesn't matter.
    let written = |m: &std::fs::Metadata| (m.ctime(), m.ctime_nsec()) >= trial.since;
    // Read from the machine by any program, or V2's own.
    let usual = |real: &Path| under(real, &MACHINE) || under(real, &["/etc", "/run"]) || home.as_deref().is_some_and(|h| real.starts_with(h.join(".v2")));
    let own_lib = |real: &Path| under(real, &SYSTEM) && OWN_LIBS.iter().any(|l| name_of(real).starts_with(l));
    let mut out = Chosen { script: script.to_path_buf(), ..Chosen::default() };
    // The report: what is packed of the project (and, below, of each folder a language is
    // installed in that isn't the system's), then what isn't packed.
    let mut own = Names::default();
    let (mut made, mut given) = (Vec::new(), Vec::new());
    let mut linked: BTreeMap<PathBuf, Names> = BTreeMap::new();
    let mut left: Vec<PathBuf> = Vec::new();
    let (mut lines, mut left_lines) = (Vec::new(), Vec::new());
    let must = |names: IndexSet<String>| {
        let one = names.len() == 1;
        format!("{}: {} must be on the machine", names.into_iter().collect::<Vec<_>>().join(", "), if one { "it" } else { "they" })
    };
    // The programs started, but by a language those of the project, which are packed; one whose
    // `#!` line names a program of the project by its path wouldn't start from the copy.
    let alone = |p: &Path| in_project(&place(p)) && !super::trial::shebang(p).is_some_and(|(i, _)| in_project(Path::new(&i)));
    let started = |others: &IndexSet<PathBuf>, by_lang: bool| {
        let names: IndexSet<String> = others.iter().filter(|p| !(by_lang && alone(p))).map(|p| name_of(p).into_owned()).collect();
        (!names.is_empty()).then(|| format!("starts {}", must(names)))
    };
    // The lines new to the list: section, command, path. And those of its own that name nothing,
    // a file of a program their language doesn't run on now, or a library of the machine's.
    let mut new: Vec<(String, String, PathBuf)> = Vec::new();
    let (mut gone, mut closed, mut old, mut theirs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let project_section = PROJECT.to_string();
    // The project's files that have a line: under any language, they go in with all of them.
    let mut lined_anywhere = HashSet::new();
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    let not_its_program = |id: &str, now: &Path| Err(format!("the trial run never started {id}, and {} has no files of the program it runs on now ({}): give it arguments that reach a {id} block", list.name(), shown(now, home.as_deref())));
    // The list's lines of no language, then the program's languages, one the script doesn't name
    // that was started all the same, and one that only the list has.
    let started_ones = trial.langs.keys().filter(|l| *l != EXEC && *l != BLOCK);
    let ids: IndexSet<&String> = std::iter::once(&project_section).chain(needs).chain(started_ones).chain(list.langs()).collect();
    for id in ids {
        let run = trial.langs.get(id);
        let is_lang = id != PROJECT;
        let mut taken = !is_lang || chosen.is_empty() || chosen.contains(id);
        let mut command: Vec<OsString> = Vec::new();
        if is_lang && run.is_none() && !needs.contains(id) {
            taken = false;
            left_lines.push((id.clone(), format!("only {} names it", list.name())));
        } else if !taken {
            left_lines.push((id.clone(), "not named in --pack=…: it must be on the machine".to_string()));
        } else if is_lang {
            command = match run {
                Some(run) => run.program().map_err(|got| format!("{id} can't be packed: its command starts another one with other arguments ({got}): name the program itself in its command (v2.toml's [lang.{id}], or its lang statement)"))?,
                // The section of the program V2 would start now.
                None => {
                    let (all, path) = (list.commands(id), now(id).0);
                    let now = path.as_deref().and_then(real);
                    let has = |test: &dyn Fn(&Path) -> bool| all.iter().find(|(words, by)| by.iter().chain(words).any(|w| test(Path::new(w))));
                    let its = has(&|w| Some(w) == path.as_deref()).or_else(|| has(&|w| now.is_none() || real(w) == now));
                    match (its, now) {
                        (Some((words, _)), _) => words.iter().map(OsString::from).collect(),
                        (None, Some(now)) if !all.is_empty() => return not_its_program(id, &now),
                        _ => Vec::new(),
                    }
                }
            };
            if command.is_empty() {
                if chosen.contains(id) {
                    return Err(format!("the trial run never started {id}, so there is nothing of it to pack: give it arguments that reach a {id} block, as in v2 build --pack={id} FILE -- ARGS"));
                }
                taken = false;
                left_lines.push((id.clone(), "the trial run never started it: it must be on the machine".to_string()));
            }
        }
        let (mut installs, mut named) = (Vec::new(), IndexMap::<PathBuf, Named>::new());
        // The program and, for a script, the interpreter the kernel started for it.
        for word in command.iter_mut().filter(|w| Path::new(w).is_absolute() && Path::new(w).is_file()) {
            let path = at_real_folder(Path::new(word)).unwrap_or_else(|| PathBuf::from(&*word));
            installs.extend(installed_in(&path, home.as_deref()));
            *word = path.into_os_string();
        }
        if taken && is_lang {
            installs.extend(home.as_deref().map(|h| h.join(".local/lib")));
        }
        let ran_on = list.words(&command);
        let its_lang = taken;
        let programs: HashSet<PathBuf> = command.iter().map(Path::new).filter(|w| w.is_absolute()).filter_map(real).collect();
        // What V2 started, where that ran the program: with it, the list still knows the program
        // when a run doesn't start the language.
        let by = run.filter(|_| taken).and_then(|r| r.started()).map(PathBuf::from).filter(|p| real(p).is_some_and(|r| !programs.contains(&r)));
        let by = by.map(|p| list.word(at_real_folder(&p).unwrap_or(p).as_os_str())).unwrap_or_default();
        let header_is_new = run.is_some() && taken && !list.has(id, &ran_on, &by);
        let header = if by.is_empty() { ran_on.clone() } else { format!("{ran_on} {BY} {}", quoted(&[by])) };
        let mut missing = Vec::new();
        for (line, its_command) in list.lines(id, &ran_on) {
            let taken = taken && its_command;
            let folder = !line.alone && line.path.is_dir();
            if !line.path.exists() && (taken || in_project(&line.path)) {
                missing.push(list.text(&line.path, line.alone));
            }
            let inside = if folder { all_in(&line.path, &project, &mut closed) } else { Vec::new() };
            for path in inside.into_iter().chain([line.path.clone()]) {
                named.entry(path).and_modify(|n| n.taken |= taken).or_insert(Named { opened: true, listed: true, taken, new: false });
            }
        }
        if is_lang && taken && run.is_none() {
            // Nothing shows that the language starts without them.
            let program = command.first().map(PathBuf::from).filter(|p| !p.is_file());
            missing.extend(program.map(|p| shown(&p, home.as_deref())));
            if !missing.is_empty() {
                return Err(format!("the trial run never started {id}, and files that {} names for it aren't there any more ({}): give it arguments that reach a {id} block, or take those lines out", list.name(), first_of(&missing)));
            }
            // Reached through a link, it may be another one than the lines are of.
            if let Some(other) = programs.iter().find(|p| !named.get(*p).is_some_and(|n| n.taken)) {
                return not_its_program(id, other);
            }
        }
        gone.append(&mut missing);
        let run_files = run.into_iter().flat_map(|r| r.files.iter().map(|(p, &o)| (p.clone(), o)).chain(r.others.iter().filter(|p| in_project(&place(p))).map(|p| (p.clone(), true))));
        let words = command.iter().map(PathBuf::from).filter(|w| w.is_absolute() && w.is_file()).map(|w| (w, true));
        for (path, opened) in run_files.chain(words) {
            let n = named.entry(path).or_insert(Named { opened, listed: false, taken, new: true });
            // Listed for the program the language ran on before: this one's now too.
            n.new |= taken && !n.taken;
            n.opened |= opened;
            n.taken |= taken;
        }
        if its_lang {
            old.extend(named.iter().filter(|(p, n)| !n.taken && !in_project(p)).map(|(p, _)| shown(p, home.as_deref())));
        }
        // All it has, and which of that needs a line.
        let (mut lined, mut unlined) = (HashSet::new(), Vec::new());
        let (mut count, mut size) = (0, 0u64);
        let mut installed: BTreeMap<PathBuf, Names> = BTreeMap::new();
        // The kernel's own folders say another thing to each process that asks.
        for (path, &Named { opened, listed, taken, new: is_new }) in named.iter().filter(|(p, _)| !under(p, &["/proc", "/sys", "/dev"])) {
            let mut links = Vec::new();
            let Some(real) = real_path(path, &mut links) else { continue };
            let Ok(meta) = std::fs::symlink_metadata(&real) else { continue };
            let path = &place(path);
            if !(meta.is_file() || meta.is_dir()) || own_lib(&real) || list.is_own(&real) {
                if listed && taken && own_lib(&real) {
                    theirs.push(shown(path, home.as_deref()));
                }
                continue;
            }
            let either = |f: &dyn Fn(&Path) -> bool| f(path) || f(&real);
            let projects = either(&in_project) && !real.components().any(|c| c.as_os_str() == "__pycache__");
            let read = opened && meta.is_file();
            let rel = if in_project(&real) { &real } else { path };
            let rel = rel.strip_prefix(&project).unwrap_or(rel);
            if meta.is_file() && !listed && (written(&meta) || inputs.iter().any(|i| real.starts_with(i))) {
                if projects && read {
                    if written(&meta) { &mut made } else { &mut given }.push((rel.to_path_buf(), real));
                }
                continue;
            }
            // A language left to the machine brings its own packages, as those of its venv.
            let its_own = !taken && either(&in_venv);
            let machine = under(&real, &MACHINE) || under(path, &MACHINE);
            let system = either(&|p| under(p, &SYSTEM));
            let install = installs.iter().find_map(|f| Some((f, real.strip_prefix(f).or(path.strip_prefix(f)).ok()?)));
            let of_lang = taken && (listed || programs.contains(&real) || !machine && (system || install.is_some()));
            if !(projects && !its_own || of_lang) {
                if taken && read && !machine && !usual(&real) && !either(&|p| p.starts_with(&project)) {
                    left.push(real);
                }
                continue;
            }
            // Asked about, and not the user's to read: the run didn't read it either.
            if meta.is_file() && !listed && std::fs::File::open(&real).is_err() {
                continue;
            }
            // Not a link that only this shell or this run had.
            let lasts = |p: &Path| in_project(p) || installs.iter().any(|f| p.starts_with(f)) || !(under(p, &["/tmp", "/run"]) || home.as_deref().is_some_and(|h| p.starts_with(h)));
            // A project's file that a link leads out of the project for: by its name there, which
            // tells that it is the project's.
            let by_name = (projects && !in_project(&real)).then(|| clean(path)).filter(|p| in_project(p) && !in_venv(p) && real_path(p, &mut Vec::new()).as_ref() == Some(&real));
            let place = (of_lang || by_name.is_none()).then(|| real.clone());
            for key in links.iter().map(|(l, _)| l.clone()).filter(|l| lasts(l)).chain(place).chain(by_name) {
                let first = lined.insert(key.clone());
                let anywhere = is_lang && (!in_project(&key) || in_venv(&key)) || lined_anywhere.insert(key.clone());
                // A new header needs a line: its program's.
                if first && (is_new && anywhere || header_is_new && programs.contains(&key)) {
                    let (id, header) = if taken { (&**id, &*header) } else { (PROJECT, "") };
                    unlined.push((id.to_string(), header.to_string(), key));
                }
            }
            let its_place = taken && (under(&real, &SYSTEM) || installs.iter().any(|f| real.starts_with(f)));
            let outside = (projects && !in_project(&real) && !its_place).then(|| led_to(path, &real, &links));
            if out.add(&real, links, &meta)? && meta.is_file() {
                if let Some(folder) = outside {
                    let rel = real.strip_prefix(&folder).unwrap_or(&real).to_path_buf();
                    linked.entry(folder).or_default().add(&rel, meta.len());
                } else if projects && in_project(&real) {
                    own.add(rel, meta.len());
                } else if let Some((folder, rel)) = install.filter(|_| !under(&real, &SYSTEM)) {
                    installed.entry(folder.clone()).or_default().add(rel, meta.len());
                } else if let (false, Some(folder), Some(name)) = (system, real.parent(), real.file_name()) {
                    // From anywhere, by the list alone.
                    installed.entry(folder.to_path_buf()).or_default().add(Path::new(name), meta.len());
                } else {
                    count += 1;
                    size += meta.len();
                }
            }
        }
        // A folder is there with what is in it; one of which the language has no file is a line.
        let filled: HashSet<&Path> = lined.iter().flat_map(|p| p.ancestors().skip(1)).chain(project.ancestors()).collect();
        new.extend(unlined.into_iter().filter(|(.., p)| matches!(out.items.get(p), Some(Item::Link(_))) || !filled.contains(&**p)));
        if taken {
            let what = if count == 0 { "the files below".to_string() } else { format!("{}, {}", files(count), mb(size)) };
            let label = if is_lang { id.clone() } else { list.name() };
            if is_lang {
                let v = now(id).1;
                let program = command[0].to_string_lossy().into_owned();
                lines.push((label.clone(), format!("{what} ({program}{})", v.map(|v| format!(", {v}")).unwrap_or_default())));
                out.langs.push((id.clone(), v, command));
            } else if count > 0 {
                lines.push((label.clone(), what));
            }
            lines.extend(installed.iter().map(|(folder, n)| (label.clone(), format!("{}: {}, {}", shown(folder, home.as_deref()), n.text(), mb(n.size)))));
        }
        left_lines.extend(run.and_then(|r| started(&r.others, true)).map(|s| (id.clone(), s)));
    }
    let closed: Vec<String> = closed.iter().map(|p| shown(p.strip_prefix(&project).unwrap_or(p), home.as_deref())).collect();
    for (names, what) in [(&gone, "not there any more"), (&closed, "can't be read"), (&old, "used by another program than its language runs on now"), (&theirs, "only the machine's own works there")] {
        if !names.is_empty() {
            left_lines.push((list.name(), format!("{}: {what}", first_of(names))));
        }
    }
    // What exec() and compiled code start they look for where the program runs, not in the copy.
    for (by, label) in [(EXEC, EXEC), (BLOCK, "compiled code")] {
        left_lines.extend(trial.langs.get(by).and_then(|run| started(&run.others, false)).map(|s| (label.to_string(), s)));
    }
    // V2 loads a library of the project from the copy too; the others the machine's loader finds.
    let mut libs = IndexSet::new();
    let blocks = trial.langs.get(BLOCK).into_iter().flat_map(|b| b.files.iter()).filter(|(p, &opened)| opened && is_library(p));
    for path in trial.libs.iter().chain(blocks.map(|(p, _)| p)) {
        let mut links = Vec::new();
        let Some(real) = real_path(path, &mut links) else { continue };
        let Ok(meta) = std::fs::symlink_metadata(&real) else { continue };
        let path = &place(path);
        if written(&meta) || usual(&real) || own_lib(&real) || name_of(&real).starts_with("libgcc_s.so") {
            continue;
        }
        if !(in_project(path) || in_project(&real)) {
            libs.insert(name_of(path).into_owned());
        } else {
            let keys = links.iter().map(|(l, _)| l).chain([&real]).filter(|k| lined_anywhere.insert((*k).clone()));
            new.extend(keys.map(|p| (PROJECT.to_string(), String::new(), p.clone())));
            let folder = led_to(path, &real, &links);
            if out.add(&real, links, &meta)? {
                match real.strip_prefix(&project) {
                    Ok(rel) => own.add(rel, meta.len()),
                    Err(_) => linked.entry(folder.clone()).or_default().add(real.strip_prefix(&folder).unwrap_or(&real), meta.len()),
                }
            }
        }
    }
    if !libs.is_empty() {
        left_lines.push(("libraries".into(), must(libs)));
    }
    // One that a link of the project leads to went in by its name there.
    let mut elsewhere: BTreeMap<String, usize> = BTreeMap::new();
    for p in left.iter().filter(|p| !out.items.contains_key(*p)) {
        *elsewhere.entry(shown(p.parent().unwrap_or(p), home.as_deref())).or_default() += 1;
    }
    if !elsewhere.is_empty() {
        let folders: Vec<String> = elsewhere.iter().map(|(folder, &n)| format!("{folder} ({})", files(n))).collect();
        left_lines.push(("elsewhere".into(), folders.join(", ")));
    }
    for (all, one, more) in [(&made, "the trial run wrote it", "the trial run wrote them"), (&given, "an argument of the trial run", "arguments of the trial run")] {
        // One that a line of another section names went in.
        let mut names = Names::default();
        all.iter().filter(|(_, real)| !out.items.contains_key(real)).for_each(|(rel, _)| names.add(rel, 0));
        if !names.tops.is_empty() {
            left_lines.push(("project".into(), names.say(one, more)));
        }
    }
    if !own.tops.is_empty() {
        lines.push(("project".into(), format!("{}, {}", own.text(), mb(own.size))));
    }
    lines.extend(linked.iter().map(|(folder, n)| ("project".into(), format!("{}: {}, {}", shown(folder, home.as_deref()), n.text(), mb(n.size)))));
    // The settings the languages ran with; an empty file without any, so that no `v2.toml` in a
    // folder above the copy counts. A program that only loads libraries, none of its own, has no copy.
    if out.any() || !needs.is_empty() {
        let toml = cfg.file.as_ref().and_then(|f| std::fs::read(f).ok()).unwrap_or_default();
        out.items.insert(project.join("v2.toml"), Item::File(From::Text(toml)));
        out.items.entry(script.to_path_buf()).or_insert(Item::Folder);
    }
    let table = |title: &str, rows: &[(String, String)]| {
        let rows: Vec<_> = rows.iter().map(|(a, b)| (shown_path(a), shown_path(b))).collect();
        let width = rows.iter().map(|(a, _)| a.chars().count()).max().unwrap_or(0);
        let rows: String = rows.iter().map(|(a, b)| format!("  {a:width$}  {b}\n")).collect();
        if rows.is_empty() { rows } else { format!("{title}\n{rows}") }
    };
    out.new = new.into_iter().map(|(id, command, p)| (id, command, p.is_dir(), p)).collect();
    out.report = table("packed:", &lines) + &table("not packed:", &left_lines);
    Ok(out)
}

fn mb(size: u64) -> String {
    if size < 1_000_000 { format!("{} KB", size.div_ceil(1000)) } else { format!("{:.1} MB", size as f64 / 1e6) }
}

fn shown(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rel) => format!("~/{}", rel.display()),
        None => path.display().to_string(),
    }
}

/// A file stands in the program in pieces of this size, each compressed on its own.
const PIECE: usize = 1 << 20;

/// `piece` as it stands in the program: its length there (u32), and its bytes, compressed if that is shorter.
fn stored(piece: &[u8]) -> Vec<u8> {
    let short = lz4::compress(piece);
    let bytes = if short.len() < piece.len() { &short[..] } else { piece };
    [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
}

/// `pieces` as they stand in the program, more than one each on a thread of its own, or on this
/// one where none can be started.
fn all_stored(pieces: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if let [piece] = &pieces[..] {
        return vec![stored(piece)];
    }
    let started: Vec<_> = pieces.into_iter().map(Arc::new).map(|p| {
        let its = p.clone();
        (spawn_helper(std::thread::Builder::new(), move || stored(&its)), p)
    }).collect();
    started.into_iter().map(|(t, p)| t.map_or_else(|_| stored(&p), |t| t.join().expect("compressing doesn't panic"))).collect()
}

/// `from`, `size` bytes of it at most, written to `to` as it stands in the program: how many
/// bytes that were, then the sum and the length of what was written. `named` is for its own errors.
fn put(from: impl Read, size: u64, to: &mut impl Write, named: impl Fn(std::io::Error) -> std::io::Error) -> std::io::Result<(u64, u64, u64)> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    let mut from = from.take(size);
    let (mut size, mut sum, mut long) = (0, SUM_START, 0);
    // The first piece that comes short is the last, also of a file that is written to meanwhile.
    let mut ended = false;
    while !ended {
        let mut pieces = Vec::new();
        while !ended && pieces.len() < threads {
            let mut piece = Vec::new();
            let n = (&mut from).take(PIECE as u64).read_to_end(&mut piece).map_err(&named)?;
            size += n as u64;
            ended = n < PIECE;
            if n > 0 {
                pieces.push(piece);
            }
        }
        for bytes in all_stored(pieces) {
            sum = sum_on(sum, &bytes);
            long += bytes.len() as u64;
            to.write_all(&bytes)?;
        }
    }
    Ok((size, sum, long))
}

impl Chosen {
    /// `real` with every link on the way to it, if it isn't there yet: whether it is new.
    fn add(&mut self, real: &Path, links: Vec<(PathBuf, PathBuf)>, meta: &std::fs::Metadata) -> Result<bool, String> {
        if real.to_str().is_none() || links.iter().any(|(l, t)| l.to_str().is_none() || t.to_str().is_none()) {
            return Err(format!("{} can't be packed: its name isn't UTF-8", real.display()));
        }
        for (link, target) in links {
            let target = if target.is_absolute() { relative_link(&link, &target) } else { target };
            self.items.entry(link).or_insert(Item::Link(target));
        }
        let new = !self.items.contains_key(real);
        self.items.entry(real.to_path_buf()).or_insert_with(|| if meta.is_dir() { Item::Folder } else { Item::File(From::Path(real.to_path_buf())) });
        Ok(new)
    }

    /// The files written to `to`, compressed, and the payload's entry `packed` that lists them.
    pub fn write(&self, to: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
        let mut list: Vec<(String, Vec<u8>)> = Vec::new();
        for (path, item) in &self.items {
            let path = path.to_string_lossy();
            match item {
                Item::Folder => list.push((format!("d{path}"), Vec::new())),
                Item::Link(target) => list.push((format!("l{path}"), target.to_string_lossy().into_owned().into_bytes())),
                Item::File(from) => {
                    let ((size, sum, long), mode, mtime) = match from {
                        From::Text(t) => (put(&t[..], t.len() as u64, to, |e| e)?, 0, 0),
                        From::Path(p) => {
                            let named = |e: std::io::Error| std::io::Error::new(e.kind(), format!("{}: {}", p.display(), crate::syntax::span::os_message(&e)));
                            let f = std::fs::File::open(p).map_err(named)?;
                            let m = f.metadata().map_err(named)?;
                            (put(f, m.len(), to, named)?, m.mode() & 0o111, m.mtime())
                        }
                    };
                    let head = [&[u8::from(mode != 0)][..], &mtime.to_le_bytes(), &size.to_le_bytes(), &sum.to_le_bytes(), &long.to_le_bytes()].concat();
                    list.push((format!("f{path}"), head));
                }
            }
        }
        for (id, version, command) in &self.langs {
            let words = std::iter::once(version.map(|v| v.to_string()).unwrap_or_default()).chain(command.iter().map(|w| w.to_string_lossy().into_owned()));
            list.push((format!("@{id}"), words.collect::<Vec<_>>().join("\0").into_bytes()));
        }
        list.push((">".into(), self.script.to_string_lossy().into_owned().into_bytes()));
        Ok(pack(&list))
    }
}

// -- the packed program ----------------------------------------------------------------------------

/// The packed files of this program, copied out.
struct Packed {
    /// The folder that stands for `/`.
    root: PathBuf,
    langs: Vec<(String, Option<Version>, Vec<String>)>,
    /// The folders of the packed libraries.
    libs: Vec<PathBuf>,
}

static PACKED: OnceLock<Packed> = OnceLock::new();
/// This program is a trial run: `starting` tells the recorder.
static TRIAL: OnceLock<()> = OnceLock::new();

/// One file of the list: its path under the root, whether it runs, its time and size, and the sum
/// and length of what stands for it in the program.
struct Listed<'a> {
    path: &'a str,
    runs: bool,
    mtime: i64,
    size: u64,
    sum: u64,
    long: u64,
}

fn listed<'a>(name: &'a str, head: &[u8]) -> Option<Listed<'a>> {
    let path = name.strip_prefix("f/")?;
    let field = |i: usize| head.get(i..i + 8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes);
    Some(Listed { path, runs: *head.first()? != 0, mtime: field(1)? as i64, size: field(9)?, sum: field(17)?, long: field(25)? })
}

/// Why a program's files can't be used: it is damaged, or they can't be written.
enum Failed {
    Damaged,
    Write(PathBuf, std::io::Error),
}

/// The packed files put where languages can start from them, from `exe`, where they end at
/// `end`: the folder of the script's copy. `Err` is why the program can't start.
pub fn open(entry: &[u8], exe: &std::fs::File, end: u64) -> Result<PathBuf, String> {
    const DAMAGED: &str = "its file was cut short or changed: copy or build it again";
    let list = unpack(entry).ok_or(DAMAGED)?;
    let all: Vec<Listed> = list.iter().filter_map(|(n, d)| listed(n, d)).collect();
    let start = all.iter().try_fold(end, |at, f| at.checked_sub(f.long)).ok_or(DAMAGED)?;
    let key = &super::cache::sha256_hex(entry)[..32];
    let cache = crate::config::home_dir().filter(|h| h.is_dir()).map(|h| h.join(".v2/cache/packed")).filter(|d| crate::config::private_dir(d).is_ok());
    let kept = match cache.map(|c| keep(&c, key, &list, &all, exe, start)) {
        Some(Ok(root)) => Some(root),
        Some(Err(Failed::Damaged)) => return Err(DAMAGED.into()),
        Some(Err(Failed::Write(..))) | None => None,
    };
    let root = match kept {
        Some(root) => root,
        // No home folder, or no room in it: a copy of this run's own.
        None => {
            let root = crate::config::rundir::run_dir()?.join("packed");
            copy_out(&root, &list, exe, start).map_err(|f| match f {
                Failed::Damaged => DAMAGED.to_string(),
                Failed::Write(p, e) => format!("cannot write {}: {}", p.display(), crate::syntax::span::os_message(&e)),
            })?;
            root
        }
    };
    let text = |d: &[u8]| String::from_utf8_lossy(d).into_owned();
    let script = list.iter().find(|(n, _)| *n == ">").map(|(_, d)| text(d)).ok_or(DAMAGED)?;
    let langs = list.iter().filter_map(|(n, d)| {
        let words = text(d);
        let mut words = words.split('\0').map(String::from);
        Some((n.strip_prefix('@')?.to_string(), words.next().and_then(|v| Version::parse(&v)), words.collect()))
    });
    let libs: IndexSet<&Path> = all.iter().map(|f| Path::new(f.path)).filter(|p| name_of(p).starts_with("lib") && name_of(p).contains(".so")).filter_map(Path::parent).collect();
    let script = root.join(script.trim_start_matches('/'));
    let _ = PACKED.set(Packed { langs: langs.collect(), libs: libs.into_iter().map(|d| root.join(d)).collect(), root });
    Ok(script)
}

/// The program a copy is of: a link beside the packed files, to its path.
const OF: &str = ".of";

/// The copy at `root` is this program's (`me`), and stays while this process runs: no other start clears it out.
fn take(root: &Path, me: &Path) {
    if let Ok(f) = std::fs::File::open(root) {
        if f.try_lock_shared().is_ok() {
            std::mem::forget(f);
        }
    }
    super::cache::used(root);
    let of = root.join(OF);
    if std::fs::read_link(&of).is_ok_and(|p| p != me) {
        let _ = std::fs::remove_file(&of);
    }
    let _ = std::os::unix::fs::symlink(me, &of);
}

/// The copy in the cache, made first if it isn't there whole.
fn keep(cache: &Path, key: &str, list: &[(&str, &[u8])], all: &[Listed], exe: &std::fs::File, start: u64) -> Result<PathBuf, Failed> {
    let root = cache.join(key);
    let me = std::env::current_exe().unwrap_or_default();
    // Its links and folders too: a home folder copied without them has every file.
    let there = |(name, data): &(&str, &[u8])| match (name.as_bytes().first(), name.get(1..).and_then(|p| p.strip_prefix('/'))) {
        (Some(b'l'), Some(p)) => std::fs::read_link(root.join(p)).is_ok_and(|t| t.as_os_str().as_bytes() == *data),
        (Some(b'd'), Some(p)) => root.join(p).is_dir(),
        _ => true,
    };
    let whole = || all.iter().all(|f| std::fs::symlink_metadata(root.join(f.path)).is_ok_and(|m| m.is_file() && m.len() == f.size)) && list.iter().all(there);
    take(&root, &me);
    if whole() {
        return Ok(root);
    }
    let at = |e| Failed::Write(root.clone(), e);
    super::cache::sweep(cache);
    // Copies of programs that were built again or deleted.
    for e in std::fs::read_dir(cache).into_iter().flatten().flatten().filter(|e| e.path() != root) {
        if std::fs::read_link(e.path().join(OF)).is_ok_and(|p| p == me || !p.exists()) {
            super::cache::clear(&e.path());
        }
    }
    let tmp = super::cache::temp_dir(cache, key).map_err(at)?;
    copy_out(&tmp, list, exe, start)?;
    // Someone deleted part of the copy there; or another start made it whole meanwhile.
    if !whole() {
        let _ = std::fs::remove_dir_all(&root);
    }
    take(&tmp, &me);
    super::cache::commit(cache, &tmp, key, all.first().map_or("", |f| f.path)).map_err(at)
}

/// The list's folders, files and links made under `root`.
fn copy_out(root: &Path, list: &[(&str, &[u8])], exe: &std::fs::File, start: u64) -> Result<(), Failed> {
    let folder = |d: &Path| std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).map_err(|e| Failed::Write(d.to_path_buf(), e));
    folder(root)?;
    let mut from = exe;
    from.seek(SeekFrom::Start(start)).map_err(|_| Failed::Damaged)?;
    let (mut buf, mut whole) = (vec![0u8; 4 + PIECE], vec![0u8; PIECE]);
    for (name, data) in list {
        // Under `root` and nowhere else, whatever the list says.
        let Some(rel) = name.get(1..).and_then(|p| p.strip_prefix('/')).filter(|p| Path::new(p).components().all(|c| matches!(c, Component::Normal(_)))) else { continue };
        let to = root.join(rel);
        if let Some(parent) = to.parent() {
            folder(parent)?;
        }
        let failed = |e| Failed::Write(to.clone(), e);
        match name.as_bytes()[0] {
            b'd' => folder(&to)?,
            b'l' => std::os::unix::fs::symlink(&*String::from_utf8_lossy(data), &to).map_err(failed)?,
            b'f' => {
                let f = listed(name, data).ok_or(Failed::Damaged)?;
                let mut out = std::fs::OpenOptions::new().write(true).create_new(true).mode(if f.runs { 0o700 } else { 0o600 }).open(&to).map_err(failed)?;
                let (mut left, mut sum) = (f.size, SUM_START);
                while left > 0 {
                    let n = PIECE.min(usize::try_from(left).unwrap_or(usize::MAX));
                    // Its length and its bytes, summed as one piece, as `put` does.
                    let (long, bytes) = buf.split_at_mut(4);
                    from.read_exact(long).map_err(|_| Failed::Damaged)?;
                    let long = u32::from_le_bytes([long[0], long[1], long[2], long[3]]) as usize;
                    from.read_exact(bytes.get_mut(..long).ok_or(Failed::Damaged)?).map_err(|_| Failed::Damaged)?;
                    sum = sum_on(sum, &buf[..4 + long]);
                    let bytes = &mut buf[4..4 + long];
                    let bytes = if bytes.len() == n {
                        bytes
                    } else {
                        lz4::expand(bytes, &mut whole[..n]).ok_or(Failed::Damaged)?;
                        &mut whole[..n]
                    };
                    out.write_all(bytes).map_err(failed)?;
                    left -= n as u64;
                }
                if sum != f.sum {
                    return Err(Failed::Damaged);
                }
                // Python takes a .pyc for its .py by the .py's time.
                let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(f.mtime.max(0) as u64);
                out.set_modified(time).map_err(failed)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// The packed language `spec`: its program in the copy. `None`: it isn't packed, or `V2_LANG_…`
/// names another program.
pub fn engine(spec: &Rc<EngineSpec>, cfg: &Config) -> Option<ResolvedEngine> {
    let p = PACKED.get()?;
    let (_, version, command) = p.langs.iter().find(|(id, ..)| **id == *spec.id)?;
    let by_env = |from: &ConfigSource| matches!(from, ConfigSource::Env(_));
    let set = match &spec.custom {
        Some(c) => c.program_from.is_some(),
        None => cfg.engines.get(&*spec.id).is_some_and(|e| e.program.as_ref().is_some_and(|p| by_env(&p.from)) || e.command.as_ref().is_some_and(|c| by_env(&c.from))),
    };
    let here = |w: &String| {
        let copy = p.root.join(w.trim_start_matches('/'));
        if w.starts_with('/') && copy.exists() { copy.into_os_string() } else { w.into() }
    };
    (!set).then(|| ResolvedEngine { spec: spec.clone(), origin: Origin::Path, argv: command.iter().map(here).collect(), version: *version, skipped: Vec::new() })
}

/// This program is a trial run from now on.
pub fn is_trial() {
    let _ = TRIAL.set(());
}

/// Before language `id` starts `program` with `env` added: the recorder told, in a trial run;
/// for a packed program, the packed libraries' folders in front of the loader's (another one that
/// `V2_LANG_…` names has its own).
pub fn starting(id: &str, program: &std::ffi::OsStr, env: &mut Vec<(OsString, OsString)>) {
    if TRIAL.get().is_some() {
        super::trial::mark(id);
    }
    let Some(p) = PACKED.get().filter(|p| !p.libs.is_empty() && Path::new(program).starts_with(&p.root)) else { return };
    const VAR: &str = "LD_LIBRARY_PATH";
    let mut value: Vec<PathBuf> = p.libs.clone();
    value.extend(std::env::var_os(VAR).filter(|v| !v.is_empty()).iter().flat_map(std::env::split_paths));
    if let Ok(v) = std::env::join_paths(value) {
        env.push((VAR.into(), v));
    }
}

/// Whether this is `v2 build --pack`'s trial run.
pub fn on_trial() -> bool {
    TRIAL.get().is_some()
}

/// `hint` for error `e` of language `id` (`code`: the one Node gave it). In a packed program a module
/// that isn't there is one the trial run didn't use: that is the hint, where there would be
/// none or one that says to install it.
pub fn hint(id: &str, e: &ErrorValue, code: &str, hint: Option<String>) -> Option<String> {
    if !PACKED.get().is_some_and(|p| p.langs.iter().any(|(l, ..)| l == id)) || hint.as_ref().is_some_and(|h| !h.contains("install")) {
        return hint;
    }
    let missing = e.foreign_type.as_deref() == Some("ModuleNotFoundError")
        || matches!(code, "MODULE_NOT_FOUND" | "ERR_MODULE_NOT_FOUND")
        || ["No module named ", "Cannot find module ", "Cannot find package "].iter().any(|m| e.message.starts_with(m))
        || (e.message.starts_with("module '") && e.message.contains("' not found:"));
    if !missing {
        return hint;
    }
    Some("this program has only what its trial runs used, and not what it found through variables like PYTHONPATH: build it again with v2 build --pack, with arguments after -- that reach this place".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_links_target_is_found_from_the_links_folder() {
        let rel = |l: &str, t: &str| relative_link(Path::new(l), Path::new(t)).display().to_string();
        assert_eq!(rel("/usr/bin/lua", "/etc/alternatives/lua"), "../../etc/alternatives/lua");
        assert_eq!(rel("/lib", "/usr/lib"), "usr/lib");
        assert_eq!(rel("/home/a/p/.venv/bin/python", "/usr/bin/python3"), "../../../../../usr/bin/python3");
    }

    #[test]
    fn a_file_that_changes_meanwhile_is_packed_as_far_as_it_was_found() {
        /// So many bytes, then its end, and then more, as a file that is written to meanwhile.
        struct Grows(Vec<usize>);
        impl Read for Grows {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(n) = self.0.first_mut() else { return Ok(0) };
                let k = buf.len().min(*n);
                buf[..k].fill(7);
                *n -= k;
                if k == 0 {
                    self.0.remove(0);
                }
                Ok(k)
            }
        }
        let put_all = |from: Grows, size: usize| {
            let mut out = Vec::new();
            let (took, sum, long) = put(from, size as u64, &mut out, |e| e).unwrap();
            // Summed piece by piece, each with its length, as `copy_out` reads them.
            let (mut again, mut left) = (SUM_START, &out[..]);
            while let Some(long) = left.first_chunk::<4>() {
                let (piece, rest) = left.split_at(4 + u32::from_le_bytes(*long) as usize);
                (again, left) = (sum_on(again, piece), rest);
            }
            assert!(sum == again && long == out.len() as u64);
            (took as usize, out)
        };
        // Longer than it was when it was opened: no more than that.
        let (took, out) = put_all(Grows(vec![4 * PIECE]), PIECE + 10);
        assert_eq!((took, out.len() < PIECE), (PIECE + 10, true));
        // Cut, and written to again: only the last piece is a short one.
        let (took, out) = put_all(Grows(vec![PIECE + PIECE / 2, PIECE]), 4 * PIECE);
        assert_eq!(took, PIECE + PIECE / 2);
        assert!(out.len() < PIECE);
        assert_eq!(put_all(Grows(vec![]), 0), (0, Vec::new()));
    }

    #[test]
    fn a_program_is_installed_in_the_folder_above_its_bin() {
        let home = Path::new("/home/a");
        let of = |p: &str| installed_in(Path::new(p), Some(home));
        assert_eq!(of("/home/a/.pyenv/versions/3.12/bin/python3"), [PathBuf::from("/home/a/.pyenv/versions/3.12")]);
        assert_eq!(of("/home/a/tools/lua/lua"), [PathBuf::from("/home/a/tools/lua")]);
        // Folders that hold more than the program.
        for p in ["/home/a/.local/bin/tool", "/home/a/bin/tool", "/home/a/tool", "/bin/tool"] {
            assert_eq!(of(p), [] as [PathBuf; 0], "{p}");
        }
    }
}
