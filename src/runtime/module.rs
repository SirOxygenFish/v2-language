//! V2 modules: parsing the import graph at startup and loading files (INTERNALS 6.1, 6.4).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::runtime::error::render_diag;
use crate::syntax::ast::*;
use crate::syntax::span::{absolute_clean, display_path, os_message, shown_path, FileId, LoadError, SourceMap, Span};
use crate::syntax::{check, lexer, parser, Diag};

/// A static diagnostic of a module file, kept until an `import` of it runs (6.1 step 2).
pub struct ModuleDiag {
    pub display: Rc<str>,
    pub line: u32,
    pub col: u32,
    pub message: String,
    /// The line and caret, and the hint, as `v2 check` prints them (2.4, 6.4).
    pub excerpt: String,
    pub hint: Option<String>,
}

/// A file read at startup or on its first import: its program, or its diagnostics.
pub enum Parsed {
    Ok { file: FileId, program: Rc<Vec<Stmt>> },
    Failed(Vec<ModuleDiag>),
}

fn module_diag(sm: &SourceMap, d: &Diag) -> ModuleDiag {
    ModuleDiag {
        display: sm.file(d.span.file).display.clone(),
        line: d.span.line,
        col: d.span.col,
        message: d.message.lines().next().unwrap_or("").to_string(),
        excerpt: crate::runtime::error::excerpt(sm, d.span),
        hint: d.hint.clone(),
    }
}

/// Load, lex, parse and check one file. `Err` holds what to print for the entry file;
/// `Parsed::Failed` holds a module's diagnostics.
pub fn parse_file(sm: &mut SourceMap, path: &Path) -> Result<Parsed, LoadError> {
    let file = match sm.load(path) {
        Ok(id) => id,
        Err(LoadError::NotUtf8 { display, line, col, message }) => {
            return Ok(Parsed::Failed(vec![ModuleDiag { display, line, col, message: message.into(), excerpt: String::new(), hint: None }]))
        }
        Err(e) => return Err(e),
    };
    let mut program = match lexer::lex(sm, file).and_then(|toks| parser::parse_program(sm, toks)) {
        Ok(p) => p,
        Err(d) => return Ok(Parsed::Failed(vec![module_diag(sm, &d)])),
    };
    let diags = check::check(&program);
    if !diags.is_empty() {
        return Ok(Parsed::Failed(diags.iter().map(|d| module_diag(sm, d)).collect()));
    }
    crate::syntax::resolve::resolve(&mut program);
    Ok(Parsed::Ok { file, program: Rc::new(program) })
}

/// Where `import "spec"` in `importer` points: relative to the importing file's folder,
/// absolute paths as is; no extension is added (6.4 step 1).
pub fn resolve(sm: &SourceMap, importer: FileId, spec: &str) -> PathBuf {
    sm.folder(importer).join(spec)
}

/// Why `import "spec"` loads no file: the `ImportError`'s message and its hint (6.4).
pub type ImportFailure = (String, Option<String>);

/// The file `import "spec"` in `importer` loads, canonical, or the `ImportError`'s message and
/// hint (6.4), with control characters escaped (2.1).
pub fn locate(sm: &SourceMap, importer: FileId, spec: &str) -> Result<PathBuf, ImportFailure> {
    locate_noted(sm, importer, spec).map(|(path, _)| path)
}

/// `locate`, and the note for a spelling that differs from the file's name on disk only in case
/// (`case_note`). A file already loaded under another canonical path (`SourceMap::same_file`) is
/// that one.
pub fn locate_noted(sm: &SourceMap, importer: FileId, spec: &str) -> Result<(PathBuf, Option<String>), ImportFailure> {
    let found = locate_raw(sm, importer, spec).map_err(|(m, hint)| (shown_path(&m), hint.map(|h| shown_path(&h))))?;
    let note = case_note(&resolve(sm, importer, spec), spec, &found);
    match sm.same_file(&found) {
        Some(id) => Ok((sm.file(id).path.clone(), note)),
        None => Ok((found, note)),
    }
}

thread_local! {
    /// Import sites whose case note was printed: one note per site in a run (6.4).
    static NOTED: std::cell::RefCell<std::collections::HashSet<(u32, u32)>> = Default::default();
}

/// Whether the case note for the import at `at` is still to be printed (once per site).
pub fn first_note(at: Span) -> bool {
    NOTED.with(|n| n.borrow_mut().insert((at.file.0, at.lo)))
}

/// `import "./REAL/Counter.V2"` that found `real/counter.v2`, on a file system that ignores case
/// (a USB stick's): `note: './REAL/Counter.V2' is spelled './real/counter.v2' on disk: …`,
/// since a case-sensitive one won't find it. The written names at its end are compared with the
/// canonical path's last ones; a link among them (whose target has its own name) is no case
/// problem (6.4).
pub fn case_note(target: &Path, spec: &str, found: &Path) -> Option<String> {
    // The written names at the end, each with where it starts in `spec`.
    let mut parts: Vec<(usize, &str)> = Vec::new();
    let mut start = 0;
    for part in spec.split('/') {
        parts.push((start, part));
        start += part.len() + 1;
    }
    let plain = |p: &str| !p.is_empty() && p != "." && p != "..";
    let k = parts.iter().rev().take_while(|(_, p)| plain(p)).count();
    let written = &parts[parts.len() - k..];
    let real: Vec<String> = found.components().rev().take(k).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if k == 0 || real.len() < k {
        return None;
    }
    let real: Vec<&String> = real.iter().rev().collect();
    let same_but_case = written.iter().zip(&real).all(|((_, w), r)| w.to_lowercase() == r.to_lowercase());
    if !same_but_case || written.iter().zip(&real).all(|((_, w), r)| *w == r.as_str()) {
        return None;
    }
    let mut at = target.to_path_buf();
    for _ in 0..k {
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        at.pop();
    }
    let spelled = format!("{}{}", &spec[..written[0].0], real.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("/"));
    Some(shown_path(&format!("note: '{spec}' is spelled '{spelled}' on disk: a case-sensitive file system, as Linux's, won't find it")))
}

/// A link on the way to a path that can't be followed (DOCS 3.10): one to something that isn't
/// there, or one in a loop.
pub struct LinkProblem {
    /// The path up to and including the link, spelled as the path was.
    pub at: PathBuf,
    /// What a link that leads nowhere names, absolute (`link_target`; `None` when it can't be
    /// read); `None` for a loop.
    target: Option<PathBuf>,
    looped: bool,
}

impl LinkProblem {
    /// `'broken' is a link to /x/gone, which isn't there`, or `… is a link in a loop`, with
    /// `name` (`'broken'`, or `it` for the path itself).
    pub fn problem(&self, name: &str) -> String {
        match (&self.target, self.looped) {
            (_, true) => format!("{name} is a link in a loop"),
            (Some(to), false) => format!("{name} is a link to {}, which isn't there", to.display()),
            (None, false) => format!("{name} is a link to something that isn't there"),
        }
    }

    /// What fixes it, for a message that ends with what to do: `remove the link (rm
    /// sub/broken), or make /x/gone`, with `link` the link as typed from the current folder
    /// (as written, or as messages show it; `remove_command`) (DOCS 3.10).
    pub fn fix(&self, link: &str) -> String {
        let remove = remove_command(link);
        match (&self.target, self.looped) {
            (Some(to), false) => format!("remove the link ({remove}), or make {}", to.display()),
            _ => format!("remove the link ({remove}), or point it somewhere else"),
        }
    }
}

/// The command that removes the link `link`.
fn remove_command(link: &str) -> String {
    format!("rm {}", crate::cli::shell_word(link))
}

/// Where the link `at` points, absolute: a relative target (`ln -s ../shared lib`) is relative to
/// the link's own folder, so `make gone` would make the wrong folder (DOCS 3.10).
pub(crate) fn link_target(at: &Path, to: &Path) -> PathBuf {
    if to.is_absolute() {
        return to.to_path_buf();
    }
    let folder = at.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    absolute_clean(&canonical(folder).unwrap_or_else(|| folder.to_path_buf()).join(to))
}

/// The start of `path` as written that is the path `at`, one of its beginnings (`a//link` of
/// `a//link/x.txt`, where `at` would print `a/link`).
pub fn written_prefix<'a>(path: &'a str, at: &Path) -> std::borrow::Cow<'a, str> {
    let ends = path.match_indices('/').map(|(i, _)| i).chain(std::iter::once(path.len()));
    match ends.map(|i| &path[..i]).find(|p| Path::new(p) == at) {
        Some(p) => p.into(),
        None => at.to_string_lossy().into_owned().into(),
    }
}

/// Whether `e` says that links lead in a loop.
pub fn is_link_loop(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ELOOP)
}

/// The first link on the way to `path`, or `path` itself, that leads nowhere or in a loop: each
/// part is looked at with `symlink_metadata`, then a link followed with `metadata` (DOCS 3.10).
/// `None` when every link leads somewhere, or a part can't be looked at (missing, unreadable).
pub fn link_problem(path: &Path) -> Option<LinkProblem> {
    let mut at = PathBuf::new();
    for c in path.components() {
        at.push(c);
        if !matches!(c, std::path::Component::Normal(_)) {
            continue;
        }
        let kind = match std::fs::symlink_metadata(&at) {
            Ok(m) => m.file_type(),
            Err(_) => return None,
        };
        if !kind.is_symlink() {
            continue;
        }
        match std::fs::metadata(&at) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(LinkProblem { target: std::fs::read_link(&at).ok().map(|to| link_target(&at, &to)), at, looped: false });
            }
            Err(e) if is_link_loop(&e) => return Some(LinkProblem { at, target: None, looped: true }),
            Err(_) => return None,
        }
    }
    None
}

/// A file builtin's failure on a path through a link that leads nowhere or in a loop (5.10):
/// `IOError: cannot write 'broken/new.txt': 'broken' is a link to /x/gone, which isn't there`,
/// `hint: remove the link (rm broken), or make /x/gone`, not a `make_dir` hint that would fail.
pub fn link_error(verb: &str, path: &str) -> Option<crate::runtime::error::ErrorValue> {
    let link = link_problem(Path::new(path))?;
    let written = written_prefix(path, &link.at);
    let name = if link.at == Path::new(path) { "it".to_string() } else { format!("'{written}'") };
    let err = crate::runtime::error::ErrorValue::new("IOError", shown_path(&format!("cannot {verb} '{path}': {}", link.problem(&name))));
    let _ = err.hint.set(shown_path(&link.fix(&written)).into());
    Some(err)
}

fn locate_raw(sm: &SourceMap, importer: FileId, spec: &str) -> Result<PathBuf, ImportFailure> {
    let target = resolve(sm, importer, spec);
    let found = match std::fs::canonicalize(&target) {
        Ok(found) => found,
        // There, but it can't be followed: a link to a file that isn't there, a link in a loop
        // (ELOOP), or the OS's reason, as for FILE (19.1).
        // A link to an anonymous pipe (/dev/stdin from a pipe, /proc/self/fd/0, <(…)) is there
        // to the OS, which follows /proc's links, though canonicalize can't name its target.
        Err(e) if std::fs::symlink_metadata(&target).is_ok() => {
            if std::fs::metadata(&target).is_ok_and(|m| !m.is_dir() && !m.is_file()) {
                return Err((format!("cannot import '{spec}': it is a pipe or a device, not a file"), None));
            }
            // A link that leads nowhere (its target absolute) or in a loop: that, and what fixes it,
            // as for a folder on the way (DOCS 3.10; the second review of round 19).
            if let Some(link) = link_problem(&target).filter(|l| l.at == target) {
                return Err((format!("cannot import '{spec}': {}", link.problem("it")), Some(link.fix(&shown(&link.at)))));
            }
            let message = if is_link_loop(&e) { format!("cannot import '{spec}': it is a link in a loop") } else { format!("cannot import '{spec}': {}", os_message(&e)) };
            return Err((message, None));
        }
        Err(e) => {
            // A link on the way that leads nowhere or in a loop, a junction too (DOCS 3.10).
            if let Some(link) = link_problem(&target) {
                let at = shown(&link.at);
                return Err((format!("cannot import '{spec}': {}", link.problem(&format!("'{at}'"))), Some(link.fix(&at))));
            }
            // There, in a folder V2 may not read (a deny inherited from it): the OS's reason.
            let lstat = std::fs::symlink_metadata(&target).err();
            if e.kind() == std::io::ErrorKind::PermissionDenied || lstat.is_some_and(|l| l.kind() == std::io::ErrorKind::PermissionDenied) {
                return Err((format!("cannot import '{spec}': {}", os_message(&e)), None));
            }
            // `import "./util" as util` for util.v2.
            let with = target.with_file_name(format!("{}.v2", target.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
            let hint = if spec.ends_with(".v2") || !with.is_file() { String::new() } else { format!(" — did you mean '{}.v2'?", trim_separators(spec)) };
            // Else a file of that folder it probably meant (`./util.v2` for Util.v2 on Linux).
            let (near, twin) = if hint.is_empty() { nearby_module(&target, spec) } else { (String::new(), None) };
            return Err((format!("cannot find module '{spec}' (looked for {}){hint}{near}", shown(&target)), twin));
        }
    };
    // A pipe or a device (a FIFO, a link to /dev/zero) would never end being read; the entry
    // FILE is refused the same way (19.1).
    if std::fs::metadata(&found).is_ok_and(|m| !m.is_dir() && !m.is_file()) {
        return Err((format!("cannot import '{spec}': it is a pipe or a device, not a file"), None));
    }
    // A folder: one of its .v2 files is what to write.
    if found.is_dir() {
        let mut names: Vec<String> = std::fs::read_dir(&found)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.to_ascii_lowercase().ends_with(".v2"))
            .collect();
        names.sort();
        let file = names.first().map_or("FILE.v2", String::as_str);
        let stem = &file[..file.len() - 3];
        let plain = stem.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') && stem.chars().all(|c| c.is_alphanumeric() || c == '_');
        let alias = if plain && file != "FILE.v2" { stem } else { "m" };
        let joined = format!("{}/{file}", spec.trim_end_matches(['/', '\\']));
        return Err((format!("cannot import '{spec}': it is a folder, and import loads a .v2 file, as in import \"{joined}\" as {alias}"), None));
    }
    // `import` loads V2 files: another language's file, or data, is used another way.
    let ext = found.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    let Some(ext) = ext.filter(|e| e != "v2") else { return Ok(found) };
    let rel = spec.strip_prefix("./").or_else(|| spec.strip_prefix(".\\")).unwrap_or(spec);
    let next = match ext.as_str() {
        "py" if !rel.contains("..") && Path::new(rel).is_relative() => {
            let module = rel.trim_end_matches(".py").replace(['/', '\\'], ".");
            format!("a Python file is imported with import {{ name }} from py.{module}")
        }
        "py" => "a Python file next to a .v2 file is imported with import { name } from py.NAME".to_string(),
        "js" | "mjs" | "cjs" => format!("a JavaScript file is imported with import {{ name }} from js.\"{spec}\""),
        "ts" | "mts" | "cts" => format!("a TypeScript file is imported with import {{ name }} from ts.\"{spec}\""),
        "lua" if !rel.contains("..") && Path::new(rel).is_relative() => {
            let module = rel.trim_end_matches(".lua").replace(['/', '\\'], ".");
            format!("a Lua file is imported with import {{ name }} from lua.{module}")
        }
        // An absolute path is read as it is: script_dir() would come before it (round 17).
        _ if Path::new(rel).is_absolute() || Path::new(rel).has_root() => {
            let mut path = String::new();
            crate::runtime::value::quoted(&rel.replace('\\', "/"), &mut path);
            format!("read a data file with read_file({path})")
        }
        _ => format!("read a data file with read_file(\"${{script_dir()}}/{}\")", rel.replace('\\', "/")),
    };
    Err((format!("cannot import '{spec}': import loads .v2 files; {next}"), None))
}

/// After a lookup of `name` in `folder` failed: a name there that is `name` in another Unicode
/// form (`größe.v2` as a Mac writes it, `o` plus a combining U+0308, for `größe.v2` typed with
/// `ö`), and what to do, as the CLI's line and the hint of an `ImportError` and a file builtin's
/// `IOError` say it (19.1, 6.4, 5.10).
pub fn unicode_twin(folder: &Path, name: &str) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    let want: String = name.nfc().collect();
    let twin = std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .find(|n| n != name && !(n.is_ascii() && name.is_ascii()) && n.nfc().eq(want.chars()))?;
    let how = "decomposed Unicode (letters plus combining accents, as macOS writes names)";
    Some(if twin.nfc().ne(twin.chars()) {
        format!("there is a '{twin}' whose name looks the same but is written in {how}: rename it")
    } else {
        format!("there is a '{twin}' whose name looks the same, but the name given is written in {how}: type it again")
    })
}

/// After a lookup of `path` failed because a folder on its way isn't there: `unicode_twin`'s hint
/// for the first folder that is missing (`größe/x.v2` when the folder is a Mac's `größe`), as the
/// CLI, an `ImportError` and a file builtin's `IOError` say it (19.1, 6.4, 5.10).
pub fn folder_twin(path: &Path) -> Option<String> {
    let mut missing = path.parent().filter(|p| !p.as_os_str().is_empty() && !p.is_dir())?;
    while let Some(parent) = missing.parent().filter(|p| !p.as_os_str().is_empty() && !p.is_dir()) {
        missing = parent;
    }
    let folder = missing.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    unicode_twin(folder, missing.file_name()?.to_str()?)
}

/// A path written without `.v2` whose last name, `name`, has a `unicode_twin` with `.v2`: as it
/// is written, its last name composed (NFC, as a keyboard types it and as the twin is once
/// renamed), plus `.v2`, for the CLI's `, and run v2 größe.v2` and an import's
/// `, and import './büyüt.v2'` (19.1, 6.4). A separator at its end is dropped (`./büyüt/`).
pub fn composed_v2(written: &str, name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let written = trim_separators(written);
    match written.strip_suffix(name) {
        Some(before) => format!("{before}{}.v2", name.nfc().collect::<String>()),
        None => format!("{written}.v2"),
    }
}

/// A path as written without the slashes it ends with and the
/// `.` parts after them, whose last name a hint changes: `hello/` and `hello/.` are `hello`, so
/// its `.v2` is `hello.v2`, not `hello/.v2`.
pub fn trim_separators(written: &str) -> &str {
    let sep = |c: char| c == '/';
    let mut w = written.trim_end_matches(sep);
    while let Some(before) = w.strip_suffix('.').filter(|b| b.ends_with(sep)) {
        w = before.trim_end_matches(sep);
    }
    w
}

/// A relative `import` of a missing `.v2` file (6.4): ` — did you mean './Util.v2'?` (the path as
/// written, `trim_separators`, with the name found) for a `.v2` file of its folder within 5.9's
/// did-you-mean distance, the names compared without `.v2`, or one whose name differs only in
/// its `.v2`'s case; a case-sensitive file system's case is named. Before those, the hint for a
/// name in another Unicode form (`unicode_twin`): PATH's, PATH`.v2`'s when PATH doesn't end in
/// `.v2` (with the import that works then), or a missing folder's on the way (`folder_twin`).
fn nearby_module(target: &Path, spec: &str) -> (String, Option<String>) {
    let (Some(folder), Some(name)) = (target.parent(), target.file_name().and_then(|n| n.to_str())) else { return (String::new(), None) };
    let with_v2 = || unicode_twin(folder, &format!("{name}.v2")).map(|t| format!("{t}, and import '{}'", composed_v2(spec, name)));
    let twin = unicode_twin(folder, name).or_else(|| if spec.ends_with(".v2") { None } else { with_v2() });
    if let Some(twin) = twin.or_else(|| folder_twin(target)) {
        return (String::new(), Some(twin));
    }
    // `./util.v2/`: the file itself, with a slash after it.
    let trimmed = trim_separators(spec);
    if trimmed.len() < spec.len() && trimmed.ends_with(name) && folder.join(name).is_file() {
        return (format!(" — did you mean '{trimmed}'?"), None);
    }
    let stem = |s: &str| s.len().checked_sub(3).filter(|&i| s.is_char_boundary(i) && s[i..].eq_ignore_ascii_case(".v2")).map(|i| s[..i].to_string());
    let Some(want) = stem(name).filter(|_| Path::new(spec).is_relative()) else { return (String::new(), None) };
    let stems: Vec<(String, String)> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| stem(&n).map(|s| (s, n)))
        .collect();
    // `./lib/Util.V2` for Util.v2: the same stem, which did-you-mean leaves out as the name itself.
    let same = stems.iter().find(|(s, n)| *s == want && n != name).map(|(_, n)| n.as_str());
    let Some(found) = same.or_else(|| {
        let close = crate::runtime::error::did_you_mean(&want, stems.iter().map(|(s, _)| s.as_str()))?;
        Some(stems.iter().find(|(s, _)| s == close).map_or(close, |(_, n)| n.as_str()))
    }) else {
        return (String::new(), None);
    };
    let spec = trim_separators(spec);
    let written = match spec.rfind(['/', '\\']) {
        Some(i) => format!("{}{found}", &spec[..=i]),
        None => found.to_string(),
    };
    let case = if found.to_lowercase() == name.to_lowercase() { " (Linux matches the case of file names)" } else { "" };
    (format!(" — did you mean '{written}'?{case}"), None)
}

/// `fs::canonicalize`, or `None` when the file is missing.
pub fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// The entry file of a run or a build loaded, parsed, checked and resolved, with every file its
/// import literals name (6.1 step 2), whose diagnostics wait for the import that reaches them. Its
/// own problems are printed, then `note` for those the parser or the checks found, and `Err` is
/// the exit code.
#[allow(clippy::type_complexity)]
pub fn load_entry(sm: &mut SourceMap, path: &str, note: &dyn Fn()) -> Result<(FileId, Vec<Stmt>, HashMap<PathBuf, Parsed>), i32> {
    let file = match sm.load(Path::new(path)) {
        Ok(id) => id,
        Err(LoadError::Io(msg, hint)) => {
            stderrln!("v2: {msg}");
            // What to do next (19.1).
            if let Some(h) = hint {
                stderrln!("{h}");
            }
            return Err(2);
        }
        Err(LoadError::NotUtf8 { display, line, col, message }) => {
            stderrln!("{display}:{line}:{col}: SyntaxError: {message}");
            return Err(1);
        }
    };
    let mut program = match lexer::lex(sm, file).and_then(|toks| parser::parse_program(sm, toks)) {
        Ok(p) => p,
        Err(d) => {
            stderr!("{}", render_diag(sm, &d));
            note();
            return Err(1);
        }
    };
    // Static checks report every violation, in source order (4.5).
    let diags = check::check(&program);
    if !diags.is_empty() {
        for d in &diags {
            stderr!("{}", render_diag(sm, d));
        }
        note();
        return Err(1);
    }
    crate::syntax::resolve::resolve(&mut program);
    let mut parsed = HashMap::new();
    parse_graph(sm, file, &program, &mut parsed);
    Ok((file, program, parsed))
}

/// 6.1 step 2: every file the `import` literals of `program` name, depth-first in source order.
/// Missing files are skipped (their `import` fails when it runs).
fn parse_graph(sm: &mut SourceMap, file: FileId, program: &[Stmt], parsed: &mut HashMap<PathBuf, Parsed>) {
    // Depth-first with an explicit stack: an import chain can be longer than the host stack.
    let entry = sm.file(file).path.clone();
    let mut stack = vec![(file, import_sites(program).into_iter())];
    while let Some((importer, sites)) = stack.last_mut() {
        let importer = *importer;
        let Some((spec, _)) = sites.next() else {
            stack.pop();
            continue;
        };
        let Ok(path) = locate(sm, importer, &spec) else { continue };
        if parsed.contains_key(&path) || path == entry {
            continue;
        }
        let Ok(result) = parse_file(sm, &path) else { continue };
        let next = match &result {
            Parsed::Ok { file, program } => Some((*file, import_sites(program).into_iter())),
            Parsed::Failed(_) => None,
        };
        parsed.insert(path, result);
        if let Some(frame) = next {
            stack.push(frame);
        }
    }
}

/// Every `import "…"` in a program with its statement's span, in source order, at any depth
/// (6.4: imports may appear in any body, including function bodies).
pub fn import_sites(program: &[Stmt]) -> Vec<(Rc<str>, Span)> {
    let mut out = Vec::new();
    let mut site = |s: &Stmt| {
        if let StmtKind::Import { path, .. } = &s.kind {
            out.push((path.clone(), s.span));
        }
    };
    walk_stmts(program, &mut site, &mut |_| {});
    out
}

/// How a path that may not exist prints in messages (2.1): `.` and `..` resolved, and the
/// longest existing part canonicalized, so case and short names match the real folder.
pub fn shown(path: &Path) -> Rc<str> {
    let clean = absolute_clean(path);
    let mut existing = clean.clone();
    let mut rest = Vec::new();
    while canonical(&existing).is_none() {
        match existing.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                existing.pop();
            }
            None => return display_path(&clean),
        }
    }
    let mut full = canonical(&existing).unwrap_or(existing);
    for name in rest.iter().rev() {
        full.push(name);
    }
    display_path(&full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spelling_that_differs_only_in_case_gets_a_note() {
        // 6.4 (round 19): the written names at the end against the canonical path's last ones.
        let base = std::env::temp_dir().join(format!("v2case-{}", std::process::id()));
        let note = |spec: &str, found: &str| case_note(&base.join(spec), spec, &base.join(found));
        assert_eq!(
            note("./REAL/Counter.V2", "real/counter.v2").as_deref(),
            Some("note: './REAL/Counter.V2' is spelled './real/counter.v2' on disk: a case-sensitive file system, as Linux's, won't find it")
        );
        // Only the parts written are compared, with the separator written.
        assert_eq!(
            note("../lib/X.v2", "lib/x.v2").as_deref(),
            Some("note: '../lib/X.v2' is spelled '../lib/x.v2' on disk: a case-sensitive file system, as Linux's, won't find it")
        );
        assert_eq!(note("./real/counter.v2", "real/counter.v2"), None);
        assert_eq!(note("./other.v2", "real.v2"), None);
    }

    /// A link to a folder.
    pub(crate) fn dir_link(link: &Path, target: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn links_that_lead_nowhere_or_in_a_loop_are_found() {
        // DOCS 3.10 (round 19): a folder part of the path.
        let d = std::env::temp_dir().join(format!("v2links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("gone")).unwrap();
        std::fs::create_dir_all(d.join("real")).unwrap();
        dir_link(&d.join("broken"), &d.join("gone"));
        std::fs::remove_dir(d.join("gone")).unwrap();
        dir_link(&d.join("loop1"), &d.join("loop2"));
        dir_link(&d.join("loop2"), &d.join("loop1"));
        dir_link(&d.join("fine"), &d.join("real"));
        let broken = link_problem(&d.join("broken").join("lib.v2")).expect("the broken link");
        assert_eq!(broken.at, d.join("broken"));
        assert_eq!(broken.problem("'broken'"), format!("'broken' is a link to {}, which isn't there", d.join("gone").display()));
        // The link as given, in the command the shell needs (`remove_command`).
        let remove = remove_command("broken");
        assert_eq!(broken.fix("broken"), format!("remove the link ({remove}), or make {}", d.join("gone").display()));
        let looped = link_problem(&d.join("loop1").join("x").join("y.v2")).expect("the loop");
        assert_eq!((looped.at.clone(), looped.problem("it")), (d.join("loop1"), "it is a link in a loop".to_string()));
        assert!(looped.fix("loop1").ends_with(" loop1), or point it somewhere else"), "{}", looped.fix("loop1"));
        // A link that leads somewhere, and a path that simply isn't there, have none.
        assert!(link_problem(&d.join("fine").join("nope.v2")).is_none());
        assert!(link_problem(&d.join("nope").join("x.v2")).is_none());
        assert_eq!(written_prefix("a/broken/x.txt", Path::new("a").join("broken").as_path()), "a/broken");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_relative_link_target_is_from_the_links_folder() {
        // DOCS 3.10 (round 19): `ln -s ../gone sub/broken` points at gone next to sub, not in the
        // current folder; an absolute target is as it is. (No folder here exists.)
        let base = std::env::temp_dir().join(format!("v2-no-such-{}", std::process::id()));
        assert_eq!(link_target(&base.join("sub").join("broken"), Path::new("../gone")), absolute_clean(&base.join("gone")));
        assert_eq!(link_target(&base.join("sub").join("broken"), Path::new("gone")), absolute_clean(&base.join("sub").join("gone")));
        assert_eq!(link_target(&base.join("broken"), &base.join("abs")), base.join("abs"));
        // A real one: its folder as it really is.
        let d = std::env::temp_dir().join(format!("v2rellink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::os::unix::fs::symlink("gone", d.join("sub").join("broken")).unwrap();
        let link = link_problem(&d.join("sub").join("broken").join("main.v2")).expect("the broken link");
        let gone = canonical(&d.join("sub")).unwrap().join("gone");
        assert_eq!(link.problem("'sub/broken'"), format!("'sub/broken' is a link to {}, which isn't there", gone.display()));
        assert_eq!(link.fix("sub/broken"), format!("remove the link (rm sub/broken), or make {}", gone.display()));
        let _ = std::fs::remove_dir_all(&d);
    }
}
