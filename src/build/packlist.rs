//! The list beside the script, `app.packlist` (INTERNALS 23.7): what the trial runs of
//! `v2 build --pack` put in the program, one path a line, so that each run adds to the ones
//! before it and a line can be added or taken out by hand. V2 only ever adds to its end.

use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::config::{split_command, trusted};

/// The section of what belongs to no language: `[project]`, and the lines above every section.
pub const PROJECT: &str = "";

/// One line: a path, and whether it is only itself, not all in it (a folder written `x/.`).
#[derive(Debug, PartialEq)]
pub struct Line {
    pub path: PathBuf,
    pub alone: bool,
}

/// The lines under one header.
#[derive(Debug, Default, PartialEq)]
struct Section {
    /// A language's id, or `PROJECT`.
    id: String,
    /// The command it ran on, as `List::words` writes it; empty: whichever it is.
    command: String,
    /// What V2 started, where that was another program that ran it (a version manager's shim).
    by: String,
    lines: Vec<Line>,
}

/// What a trial run used: the language's id or `PROJECT`, its header's command, whether the path is
/// only itself, and the path.
pub type New = (String, String, bool, PathBuf);

pub struct List {
    file: PathBuf,
    /// Its folder, which its lines start from, and the project's.
    base: PathBuf,
    project: PathBuf,
    sections: Vec<Section>,
}

/// Between a section's command and what V2 started that ran it.
pub const BY: &str = "<-";

/// Words as `split_command` reads them back.
pub fn quoted(words: &[String]) -> String {
    let word = |w: &String| {
        let plain = !w.is_empty() && !w.contains(|c: char| c.is_whitespace() || c == '"' || c == '\'');
        // Quoted parts side by side are one word: a `"` goes in single quotes.
        if plain { w.clone() } else { format!("\"{}\"", w.replace('"', "\"'\"'\"")) }
    };
    words.iter().map(word).collect::<Vec<_>>().join(" ")
}

/// `path` without `.` and `..`, by its text.
pub fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

impl List {
    /// The list of the program `out`; empty when there is none.
    pub fn read(out: &Path, project: &Path) -> Result<List, String> {
        let mut file = out.as_os_str().to_os_string();
        file.push(".packlist");
        let folder = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let base = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.into());
        let list = List { file: file.into(), base, project: project.into(), sections: Vec::new() };
        let text = match std::fs::read_to_string(&list.file) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(list),
            Err(e) => return Err(format!("cannot read {}: {}", list.file.display(), crate::syntax::span::os_message(&e))),
        };
        // It chooses what of this computer goes into a program that is given away.
        if !trusted(&list.file) {
            return Err(format!("{} belongs to another user, and V2 reads only yours or root's: delete it, or build in a folder of your own", list.file.display()));
        }
        list.parse(&text)
    }

    fn parse(self, text: &str) -> Result<List, String> {
        let mut list = List { sections: vec![Section::default()], ..self };
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if let Some(header) = line.strip_prefix('[') {
                let wrong = || format!("{}:{}: not a section's line, as `[py] /usr/bin/python3` is (a file whose name starts with [ is written ./[…)", list.file.display(), n + 1);
                let (id, command) = header.split_once(']').ok_or_else(wrong)?;
                let mut words = split_command(command).map_err(|_| wrong())?;
                let by = words.iter().position(|w| w == BY).map(|i| words.split_off(i)[1..].join(" ")).unwrap_or_default();
                let id = if id == "project" && words.is_empty() { PROJECT } else { id };
                list.sections.push(Section { id: id.into(), command: quoted(&words), by, lines: Vec::new() });
            } else if let Some(line) = list.line(line) {
                list.sections.last_mut().expect("the first one").lines.push(line);
            }
        }
        Ok(list)
    }

    /// Its name, for messages.
    pub fn name(&self) -> String {
        self.file.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    fn line(&self, text: &str) -> Option<Line> {
        (!text.is_empty() && !text.starts_with('#')).then(|| Line { path: clean(&self.base.join(text)), alone: text.ends_with("/.") })
    }

    /// The languages it has sections of.
    pub fn langs(&self) -> impl Iterator<Item = &String> {
        self.sections.iter().map(|s| &s.id).filter(|id| *id != PROJECT)
    }

    /// The lines of language `id`, each with whether it counts for `command` (`words`' text): those
    /// of another one are that program's files.
    pub fn lines<'a>(&'a self, id: &'a str, command: &'a str) -> impl Iterator<Item = (&'a Line, bool)> {
        self.sections.iter().filter(move |s| s.id == id).flat_map(move |s| s.lines.iter().map(move |l| (l, s.command.is_empty() || s.command == command)))
    }

    /// The commands language `id` ran on, the last one first, each with what V2 started for it
    /// (its own words where that was the program).
    pub fn commands(&self, id: &str) -> Vec<(Vec<String>, Vec<String>)> {
        let path = |w: String| if w.starts_with("./") || w.starts_with("../") { clean(&self.base.join(&w)).to_string_lossy().into_owned() } else { w };
        let of = |s: &Section| {
            let words: Vec<String> = split_command(&s.command).unwrap_or_default().into_iter().map(path).collect();
            let started = if s.by.is_empty() { words.clone() } else { vec![path(s.by.clone())] };
            (words, started)
        };
        self.sections.iter().rev().filter(|s| s.id == id && !s.command.is_empty()).map(of).collect()
    }

    /// Whether a section has this header.
    pub fn has(&self, id: &str, command: &str, by: &str) -> bool {
        self.sections.iter().any(|s| s.id == id && s.command == command && s.by == by)
    }

    /// A word of a command as a section's line has it, but for quotes.
    pub fn word(&self, w: &std::ffi::OsStr) -> String {
        if !Path::new(w).starts_with(&self.project) {
            return w.to_string_lossy().into_owned();
        }
        let text = self.text(Path::new(w), false);
        if text.starts_with("./") || text.starts_with("../") { text } else { format!("./{text}") }
    }

    /// A command as a section's line has it.
    pub fn words(&self, command: &[impl AsRef<std::ffi::OsStr>]) -> String {
        quoted(&command.iter().map(|w| self.word(w.as_ref())).collect::<Vec<_>>())
    }

    /// Whether `path` is the program this list is for, or the list.
    pub fn is_own(&self, path: &Path) -> bool {
        let list = self.base.join(self.name());
        path == list || path == list.with_extension("")
    }

    /// `path` as a line has it: in the project from the list's folder, else absolute.
    pub fn text(&self, path: &Path, alone: bool) -> String {
        let mut text = path.to_string_lossy().into_owned();
        if path.starts_with(&self.project) {
            let up = self.base.components().count() - self.base.components().zip(path.components()).take_while(|(a, b)| a == b).count();
            let rest: PathBuf = path.components().skip(self.base.components().count() - up).collect();
            text = format!("{}{}", "../".repeat(up), rest.display());
            if text.starts_with(['#', '[']) || text.starts_with(char::is_whitespace) || text.is_empty() {
                text.insert_str(0, "./");
            }
        }
        if alone {
            text.push_str("/.");
        }
        text
    }

    /// `new` as the text to add to its end, which has `text` now, and how many lines that is.
    fn added(&self, new: &[New], text: &str) -> (String, usize) {
        let (mut there, mut header) = (HashSet::new(), "");
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                header = line;
            } else {
                there.insert((header, line));
            }
        }
        let (mut text, mut n, mut under) = (String::new(), 0, None);
        for (id, command, alone, path) in new {
            let line = self.text(path, *alone);
            // A name no line can hold, as one with a line break: only in this build.
            if line.contains('\n') || command.contains('\n') || self.line(line.trim()) != Some(Line { path: path.clone(), alone: *alone }) {
                continue;
            }
            let header = if id == PROJECT { "[project]".to_string() } else { format!("[{id}] {command}") };
            if there.contains(&(&*header, line.trim())) {
                continue;
            }
            if under != Some((id, command)) {
                text.push_str(&format!("\n{header}\n"));
                under = Some((id, command));
            }
            text.push_str(&line);
            text.push('\n');
            n += 1;
        }
        (text, n)
    }

    /// `new` put at its end, and how many lines that was; the file is made if it isn't there. Other
    /// builds of the program may do the same now: each adds what the others haven't.
    pub fn add(&self, new: &[New]) -> Result<usize, String> {
        if self.added(new, "").1 == 0 {
            return Ok(0);
        }
        let mut open = std::fs::OpenOptions::new();
        open.read(true).append(true);
        // A new file of V2's own, never another user's or a link of theirs that was put there meanwhile.
        let opened = match open.clone().create_new(true).open(&self.file) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && trusted(&self.file) => open.open(&self.file),
            opened => opened,
        };
        let head = "# What v2 build --pack puts in the program. Each trial run adds the files it used. A line can be\n# added (a path from this folder, or an absolute one; a folder's name puts in all it holds) or taken out.\n";
        let add = |mut f: std::fs::File| {
            // Until `f` is closed. A file system without locks: two builds may add the same line.
            let _ = f.lock();
            let mut there = String::new();
            f.read_to_string(&mut there)?;
            let (text, n) = self.added(new, &there);
            f.write_all(if there.is_empty() { format!("{head}{text}") } else { text }.as_bytes())?;
            Ok(n)
        };
        opened.and_then(add).map_err(|e| format!("cannot write {}: {}", self.file.display(), crate::syntax::span::os_message(&e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexSet;

    fn list(text: &str) -> Result<List, String> {
        List { file: "app.packlist".into(), base: "/p/sub".into(), project: "/p".into(), sections: Vec::new() }.parse(text)
    }

    #[test]
    fn lines_are_read_from_the_lists_folder() {
        let list = list("# mine\r\n  data/a.json \r\n../up.txt\n\n[py] /usr/bin/python3\n/usr/lib/x/.\n./[id].js\n./#1\n[py]\nany/\n[js] ./bin/node\n[project]\n/abs\n").unwrap();
        let of = |id: &str, command: &str| list.lines(id, command).map(|(l, its)| format!("{}{}{}", l.path.display(), if l.alone { " alone" } else { "" }, if its { "" } else { " old" })).collect::<Vec<_>>();
        assert_eq!(of(PROJECT, ""), ["/p/sub/data/a.json", "/p/up.txt", "/abs"]);
        assert_eq!(of("py", "/usr/bin/python3"), ["/usr/lib/x alone", "/p/sub/[id].js", "/p/sub/#1", "/p/sub/any"]);
        assert_eq!(of("py", "/usr/bin/pypy3"), ["/usr/lib/x alone old", "/p/sub/[id].js old", "/p/sub/#1 old", "/p/sub/any"]);
        assert_eq!(list.langs().collect::<IndexSet<_>>().into_iter().collect::<Vec<_>>(), ["py", "js"]);
        let command = |id: &str| list.commands(id).into_iter().map(|(c, by)| format!("{c:?} {by:?}")).collect::<Vec<_>>();
        assert_eq!(command("py"), [r#"["/usr/bin/python3"] ["/usr/bin/python3"]"#]);
        assert_eq!(command("js"), [r#"["/p/sub/bin/node"] ["/p/sub/bin/node"]"#]);
        assert_eq!(command("lua"), [""; 0]);
    }

    #[test]
    fn a_header_has_what_v2_started_too() {
        let list = list("[py] \"/v/3.12/python\"  <- \"/my shims/python3\"\nx\n[py] /v/3.13/python <- ./shim\n").unwrap();
        assert_eq!(list.commands("py"), [(vec!["/v/3.13/python".into()], vec!["/p/sub/shim".into()]), (vec!["/v/3.12/python".into()], vec!["/my shims/python3".into()])]);
        assert!(list.has("py", "/v/3.12/python", "/my shims/python3") && !list.has("py", "/v/3.12/python", ""));
        assert_eq!(list.lines("py", "/v/3.12/python").map(|(_, its)| its).collect::<Vec<_>>(), [true]);
    }

    #[test]
    fn what_is_added_reads_back_as_it_was() {
        let list = list("").unwrap();
        for command in [&["/usr/bin/python3"][..], &["/p/sub/.venv/bin/python"], &["/p/tools/my py", "-X", "a \"b\"", "it's", "'\""], &["/bin/sh", ""]] {
            let mut again = List { sections: vec![], ..self::list("").unwrap() };
            again.sections.push(Section { id: "x".into(), command: list.words(command), ..Section::default() });
            assert_eq!(again.commands("x")[0].0, command, "{}", list.words(command));
        }
        let new = |id: &str, command: &str, path: &str, alone: bool| (id.to_string(), command.to_string(), alone, PathBuf::from(path));
        let new = [
            new("py", "/usr/bin/python3", "/usr/bin/python3", false),
            new("py", "/usr/bin/python3", "/p/sub/[id].js", false),
            new("py", "/usr/bin/python3", "/p/up.txt", false),
            new(PROJECT, "", "/p/sub/#1", false),
            new(PROJECT, "", "/p/sub/empty", true),
            new(PROJECT, "", "/p/sub/two\nlines", false),
            new(PROJECT, "", "/p/sub/end ", false),
            new(PROJECT, "", "/p/sub/ start", false),
        ];
        let (text, n) = list.added(&new, "");
        assert_eq!((&*text, n), ("\n[py] /usr/bin/python3\n/usr/bin/python3\n./[id].js\n../up.txt\n\n[project]\n./#1\nempty/.\n./ start\n", 6));
        // What another build added meanwhile isn't added again, but for another program's lines.
        assert_eq!(list.added(&new, &text), (String::new(), 0));
        let theirs = "# mine\n[py] /usr/bin/python3\n./[id].js\n[py] /usr/bin/pypy3\n../up.txt\n [project] \n#1\n empty/. \n";
        assert_eq!(list.added(&new, theirs), ("\n[py] /usr/bin/python3\n/usr/bin/python3\n../up.txt\n\n[project]\n./#1\n./ start\n".into(), 4));
    }

    #[test]
    fn a_header_that_isnt_one_is_an_error_with_its_line() {
        for wrong in ["[py", "[py] \"/usr/bin/x"] {
            let said = "app.packlist:2: not a section's line, as `[py] /usr/bin/python3` is (a file whose name starts with [ is written ./[…)";
            assert_eq!(list(&format!("a\n{wrong}\n")).err().as_deref(), Some(said));
        }
    }
}
