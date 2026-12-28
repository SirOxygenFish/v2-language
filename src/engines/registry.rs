//! Tag resolution (INTERNALS 7.1, 7.3).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::resolve::{CacheMode, Lookup, NotFound, Origin, ProbeCache, Prober, RealProber, ResolvedEngine, Resolver, Status};
use super::spec::{builtins, custom_spec, CustomCfg, EngineSpec};
use crate::config::Config;
use crate::runtime::error::{did_you_mean, fail, Exec};
use crate::syntax::scan::{canonical_tag, ALIASES};

type Resolution = Result<Rc<ResolvedEngine>, Rc<NotFound>>;

/// The `lang` statement that makes a shell's tag a run language (DOCS 5): shells aren't built in.
pub(crate) fn shell_engine(tag: &str) -> Option<String> {
    let (command, ext) = match tag {
        "sh" | "bash" | "zsh" | "shell" => (format!("{} {{file}}", if tag == "zsh" { "zsh" } else { "bash" }), "sh"),
        "pwsh" | "powershell" | "ps1" => ("pwsh -NoProfile -File {file}".to_string(), "ps1"),
        _ => return None,
    };
    Some(format!("lang {tag} {{ run: \"{command}\", ext: \"{ext}\" }}"))
}

/// Why the program of a custom language can't be run though `file` is there, and what to do about it (7.4); `None` when it isn't
/// there. A program `by_variable` (`V2_LANG_<TAG>`) is one word: none can go before it.
fn unusable(file: &std::path::Path, by_variable: bool) -> Option<(String, String)> {
    use std::io::{Error, ErrorKind, Read};
    let refused = |e: Error| Some((format!("can't be run: {}", crate::syntax::span::os_message(&e)), String::new()));
    let meta = match std::fs::metadata(file) {
        Ok(m) => m,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return None,
        Err(e) => return refused(e),
    };
    if !meta.is_file() {
        return Some((format!("is {}, not a program", if meta.is_dir() { "a folder" } else { "a pipe or a device" }), String::new()));
    }
    // Marked, but not for this user, or on a disk mounted noexec.
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0 {
        return refused(Error::from_raw_os_error(libc::EACCES));
    }
    let mut start = Vec::new();
    if let Err(e) = std::fs::File::open(file).and_then(|f| f.take(4).read_to_end(&mut start)) {
        return refused(e);
    }
    let word = crate::syntax::span::shown_path(&crate::cli::shell_word(&file.display().to_string()));
    // Once marked, a compiled program or a script with a `#!` line starts by itself; any other would be read by sh, whatever
    // language it is in.
    Some(if start.starts_with(b"#!") || start == b"\x7fELF" {
        ("isn't marked as a program".into(), format!("; mark it once with chmod +x {word}"))
    } else {
        ("isn't marked as a program and has no #! line".into(), if by_variable { String::new() } else { format!("; run it through its program: PROGRAM {word} …") })
    })
}

/// The engines of this run. Resolution is lazy and memoized per id, failures included (7.1).
pub struct Registry {
    specs: Vec<Rc<EngineSpec>>,
    cfg: Rc<Config>,
    lookup: Lookup,
    prober: Box<dyn Prober>,
    cache: RefCell<ProbeCache>,
    resolved: RefCell<HashMap<Rc<str>, Resolution>>,
}

impl Registry {
    pub fn new(cfg: Rc<Config>, prober: Box<dyn Prober>, lookup: Lookup, cache: ProbeCache) -> Registry {
        let mut specs: Vec<Rc<EngineSpec>> = builtins().into_iter().map(Rc::new).collect();
        // Custom engines (17.2): every validated `[lang.<tag>]` table with `run` or `adapter`.
        specs.extend(cfg.custom_engines.iter().map(|(tag, c)| Rc::new(custom_spec(tag, c.clone()))));
        Registry { specs, cfg, lookup, prober, cache: RefCell::new(cache), resolved: RefCell::new(HashMap::new()) }
    }

    /// The registry of a run or of doctor: real probes, the process environment, and the probe
    /// cache in `mode` (off without a home folder, 18.1).
    pub fn real(cfg: Rc<Config>, mode: CacheMode) -> Registry {
        let home = crate::config::home_dir();
        let mode = if home.is_some() { mode } else { CacheMode::Off };
        let cache = ProbeCache::open(home.as_deref(), mode);
        Registry::new(cfg, Box::new(RealProber), Lookup::from_env(), cache)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn specs(&self) -> &[Rc<EngineSpec>] {
        &self.specs
    }

    /// The id that a tag or alias names: `python` → `py`. Tags are case-sensitive (7.3).
    pub fn canonical(&self, tag: &str) -> Option<&Rc<EngineSpec>> {
        let id = canonical_tag(tag);
        self.specs.iter().find(|s| &*s.id == id)
    }

    /// Resolve an engine by id, once per run.
    pub fn resolve(&self, spec: &Rc<EngineSpec>) -> Resolution {
        if let Some(r) = self.resolved.borrow().get(&spec.id) {
            return r.clone();
        }
        // In a program that carries it (23.7): from there, with nothing probed.
        let packed = crate::build::packed::engine(spec, &self.cfg);
        let r = match &spec.session_of {
            _ if packed.is_some() => Ok(packed.expect("just seen")),
            _ if spec.custom.is_some() => self.resolve_custom(spec),
            Some(host) => {
                let host_spec = self.specs.iter().find(|s| s.id == *host).cloned().expect("a built-in session engine");
                super::resolve::resolve_ts(spec, self.resolve(&host_spec).as_deref().map_err(|e| &**e))
            }
            None => {
                let mut cache = self.cache.borrow_mut();
                let mut r = Resolver { cfg: &self.cfg, lookup: &self.lookup, prober: &*self.prober, cache: &mut cache };
                let result = r.resolve(spec);
                cache.save();
                result
            }
        };
        let r: Resolution = r.map(Rc::new).map_err(Rc::new);
        self.resolved.borrow_mut().insert(spec.id.clone(), r.clone());
        r
    }

    /// 7.6: a build's own compiler (rustc as rustup picks it in the user's folder), probed and
    /// judged like a candidate, its verdict cached by its own path.
    pub fn check_program(&self, id: &str, argv: &[std::ffi::OsString]) -> Result<(), String> {
        let Some(spec) = self.canonical(id) else { return Ok(()) };
        let mut cache = self.cache.borrow_mut();
        let mut r = Resolver { cfg: &self.cfg, lookup: &self.lookup, prober: &*self.prober, cache: &mut cache };
        let judged = r.check(spec, argv);
        cache.save();
        judged.map(|_| ())
    }

    /// A custom engine resolves only `command[0]` (17.1, 7.5): a path (already absolute, 18.1)
    /// must be an executable file; a bare name is looked up on `PATH`. Nothing is probed or
    /// started.
    pub(crate) fn resolve_custom(&self, spec: &Rc<EngineSpec>) -> Result<ResolvedEngine, NotFound> {
        use crate::config::ConfigSource;
        let c = spec.custom.as_ref().expect("a custom spec");
        let program = &c.command[0];
        let path_like = program.contains('/');
        let found = if path_like {
            let p = std::path::PathBuf::from(program);
            (p.is_file() && super::resolve::executable(&p)).then_some(p)
        } else {
            super::resolve::first_program(program, &self.lookup)
        };
        let in_toml = c.origin.ends_with("v2.toml");
        // Doctor's FROM: the variable that set the program, else `v2.toml` or the call site.
        let source = match (&c.program_from, in_toml) {
            (Some(var), _) => ConfigSource::Env(var.clone()),
            (None, true) => ConfigSource::Project(c.origin.clone().into()),
            (None, false) => ConfigSource::Env(c.origin.clone()),
        };
        let Some(path) = found else {
            let set_by = c.program_from.as_ref().map(|v| format!("set by {v}, ")).unwrap_or_default();
            let declared = format!("({set_by}language declared {} {})", if in_toml { "in" } else { "at" }, c.origin);
            // `/proj/./tool.sh` without the `.`, as `first_program` gives it.
            let file: std::path::PathBuf = std::path::Path::new(program).components().collect();
            if let Some((why, fix)) = path_like.then(|| unusable(&file, c.program_from.is_some())).flatten() {
                let shown = file.display().to_string();
                let message = format!("'{0}' {why} {declared}{fix}", crate::syntax::span::shown_path(&shown));
                return Err(NotFound { status: Status::Broken, message, command: Some(shown), from: Some(super::resolve::source_label(&source)), skipped: Vec::new() });
            }
            // 7.4: `'perl' not found on PATH (engine declared in /proj/v2.toml)`, or `at
            // main.v2:3`; with the hints of a configured command (18.1, 18.5).
            let mut hint = match crate::config::unexpanded(program) {
                Some(var) => format!("; V2 doesn't expand {var}: write the path out"),
                None => String::new(),
            };
            if c.program_from.is_none() {
                if let Some(h) = crate::config::configured_escape_hint(std::path::Path::new(program), &source, c.kind.key()) {
                    hint = format!("; {h}");
                }
            }
            let message = format!("'{}' not found{} {declared}{hint}", crate::syntax::span::shown_path(program), if path_like { "" } else { " on PATH" });
            // Doctor's missing row: `-` in the other columns, the message in its note (19.2).
            return Err(NotFound { status: Status::Missing, message, command: None, from: None, skipped: Vec::new() });
        };
        // The program alone, as for a built-in run engine: `run_command` adds the rest.
        let argv = vec![path.into_os_string()];
        Ok(ResolvedEngine { spec: spec.clone(), origin: Origin::Config(source), argv, version: None, skipped: Vec::new() })
    }

    /// A run engine's whole argv, `{file}` still in it (17.3): the resolved program, then a
    /// configured command's other words, else 7.2's fixed args.
    pub fn run_command(&self, e: &ResolvedEngine) -> Vec<std::ffi::OsString> {
        let configured: Option<&[String]> = match &e.spec.custom {
            Some(c) => Some(&c.command),
            None => self.cfg.engines.get(&*e.spec.id).and_then(|c| c.command.as_ref()).map(|c| c.value.as_slice()),
        };
        let rest: Vec<std::ffi::OsString> = match configured {
            Some(words) => words[1..].iter().map(std::ffi::OsString::from).collect(),
            None => e.spec.fixed_args.iter().map(|a| std::ffi::OsString::from(&**a)).collect(),
        };
        e.argv.iter().cloned().chain(rest).collect()
    }

    /// A `lang` statement (17.2): a custom engine registered at run time, once `taken` says that
    /// its tag is free.
    pub fn declare(&mut self, tag: &str, cfg: CustomCfg) {
        self.specs.push(Rc::new(custom_spec(tag, cfg)));
    }

    /// Why a `lang` statement can't declare `tag` (17.2): a built-in tag or alias, or a tag
    /// already declared. Checked before the other keys, so `lang py { … }` says what is wrong.
    pub fn taken(&self, tag: &str) -> Option<String> {
        let existing = self.canonical(tag)?;
        Some(match &existing.custom {
            Some(c) => format!("language '{tag}' is already declared ({})", c.origin),
            None => format!("'{tag}' is a built-in language — configure it in [lang.{}] in v2.toml", existing.session_of.as_deref().unwrap_or(&existing.id)),
        })
    }

    /// Doctor: whether a resolved engine's program really starts, with the startup variables set
    /// (19.2; `resolve::start_failure`).
    pub fn start_failure(&self, e: &ResolvedEngine) -> Option<String> {
        super::resolve::start_failure(&*self.prober, &e.spec, &e.argv)
    }

    /// A block's tag or a selector's engine: `UnknownLangError` or `LangNotFoundError`, a fresh error
    /// each time so every use gets its own location (7.3, 7.8).
    pub fn resolve_tag(&self, tag: &str) -> Exec<Rc<ResolvedEngine>> {
        let Some(spec) = self.canonical(tag).cloned() else {
            return fail("UnknownLangError", self.unknown_message(tag));
        };
        self.resolve(&spec).or_else(|nf| fail("LangNotFoundError", nf.message.clone()))
    }

    /// `unknown language '@pyhton' (did you mean '@py'?)`, or the list of known languages (7.3).
    pub fn unknown_message(&self, tag: &str) -> String {
        let ids: Vec<&str> = self.specs.iter().map(|s| &*s.id).collect();
        // Names of the tools rather than the languages (`@node`, `npm.lodash`, `pip.numpy`).
        let tool = match tag {
            "node" | "nodejs" | "npm" | "deno" | "bun" => Some(("js", "npm packages are imported with js.NAME, as in import { chunk } from js.lodash")),
            "python3" | "py3" | "pip" | "pypi" => Some(("py", "Python modules are imported with py.NAME, as in import { mean } from py.statistics")),
            _ => None,
        };
        if let Some((id, how)) = tool {
            return format!("unknown language '@{tag}' (did you mean '@{id}'? {how})");
        }
        // A shell isn't a built-in engine (7.2): V2 runs programs itself, and a shell is one
        // `lang` statement away.
        if let Some(declare) = shell_engine(tag) {
            return format!("unknown language '@{tag}': V2 has no built-in shell blocks: run a program with exec([\"git\", \"status\"]), or declare the shell first: {declare}");
        }
        let names = self.specs.iter().flat_map(|s| std::iter::once(&*s.id).chain(ALIASES.iter().filter(|a| a.1 == &*s.id).map(|a| a.0)));
        match did_you_mean(tag, names).and_then(|n| self.canonical(n)) {
            Some(spec) => format!("unknown language '@{tag}' (did you mean '@{}'?)", spec.id),
            None => format!("unknown language '@{tag}' — known languages: {}; declare it in [lang.{tag}] in v2.toml, or with a lang statement", ids.join(", ")),
        }
    }

    /// `has_lang(name)`: false for an unknown tag, else whether resolution succeeds;
    /// it may probe but never starts a session (7.3).
    pub fn engine_available(&self, tag: &str) -> bool {
        self.canonical(tag).cloned().is_some_and(|spec| self.resolve(&spec).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::resolve::ProbeOutcome;
    use std::cell::Cell;
    use std::ffi::OsString;

    /// Answers every probe like a healthy Python 3.12 / Node 24, and counts the calls.
    struct Counting(Rc<Cell<usize>>);

    impl Prober for Counting {
        fn probe(&self, argv: &[OsString], _: &[(OsString, OsString)], _: Option<std::time::Duration>) -> ProbeOutcome {
            self.0.set(self.0.get() + 1);
            let name = argv[0].to_string_lossy().to_lowercase();
            let output = if name.contains("node") { "v24.11.1\n" } else { "Python 3.12.1\n" };
            ProbeOutcome::Exited { code: Some(0), output: output.into() }
        }
    }

    fn registry(path: Option<OsString>) -> (Registry, Rc<Cell<usize>>) {
        let calls = Rc::new(Cell::new(0));
        let lookup = Lookup { path, cwd: std::env::temp_dir(), startup: Vec::new() };
        let reg = Registry::new(Rc::new(Config::default()), Box::new(Counting(calls.clone())), lookup, ProbeCache::off());
        (reg, calls)
    }

    #[test]
    fn aliases_canonicalize() {
        let (reg, _) = registry(None);
        for (tag, id) in [("py", "py"), ("python", "py"), ("js", "js"), ("javascript", "js"), ("ts", "ts"), ("typescript", "ts"), ("csharp", "cs"), ("lua", "lua")] {
            assert_eq!(reg.canonical(tag).map(|s| &*s.id), Some(id), "{tag}");
        }
        for tag in ["PY", "perl", "sh", "bash", "pwsh", "cmd"] {
            assert!(reg.canonical(tag).is_none(), "{tag}");
        }
        for (tag, id) in [("c", "c"), ("cpp", "cpp"), ("cxx", "cpp"), ("rust", "rust"), ("rs", "rust")] {
            assert_eq!(reg.canonical(tag).map(|s| &*s.id), Some(id), "{tag}");
        }
    }

    #[test]
    fn unknown_tag_messages() {
        let (reg, _) = registry(None);
        assert_eq!(reg.unknown_message("pyhton"), "unknown language '@pyhton' (did you mean '@py'?)");
        assert_eq!(reg.unknown_message("javscript"), "unknown language '@javscript' (did you mean '@js'?)");
        assert_eq!(reg.unknown_message("PY"), "unknown language '@PY' (did you mean '@py'?)");
        let known = "py, js, ts, c, cpp, rust, zig, go, lua, ruby, java, cs";
        assert_eq!(reg.unknown_message("perl"), format!("unknown language '@perl' — known languages: {known}; declare it in [lang.perl] in v2.toml, or with a lang statement"));
        // A later tag one edit away from a known one is not a typo of it.
        assert_eq!(reg.unknown_message("rubby"), "unknown language '@rubby' (did you mean '@ruby'?)");
        // A shell says how to declare one (DOCS 5).
        assert_eq!(reg.unknown_message("sh"), "unknown language '@sh': V2 has no built-in shell blocks: run a program with exec([\"git\", \"status\"]), or declare the shell first: lang sh { run: \"bash {file}\", ext: \"sh\" }");
        let Err(crate::runtime::error::Flow::Error(e)) = reg.resolve_tag("nosuch") else { panic!("an error") };
        assert_eq!(&*e.kind, "UnknownLangError");
    }

    #[test]
    fn failures_memoized_unknown_not() {
        // No PATH at all: py is missing, once.
        let (reg, calls) = registry(Some(OsString::new()));
        for _ in 0..3 {
            let Err(crate::runtime::error::Flow::Error(e)) = reg.resolve_tag("python") else { panic!("not found") };
            assert_eq!(&*e.kind, "LangNotFoundError");
            assert!(e.message.starts_with("language 'py' (Python) not found\ntried: python3, python"), "{}", e.message);
        }
        assert_eq!(reg.resolved.borrow().len(), 1);
        assert!(!reg.engine_available("nosuch"));
        assert!(!reg.resolved.borrow().contains_key("nosuch"));
        assert_eq!(calls.get(), 0, "nothing on PATH to probe");
    }

    #[test]
    fn a_failure_found_by_probing_is_memoized() {
        // 7.1: a too-old python on PATH is probed once, however often py is asked for.
        struct Old(Rc<Cell<usize>>);
        impl Prober for Old {
            fn probe(&self, _: &[OsString], _: &[(OsString, OsString)], _: Option<std::time::Duration>) -> ProbeOutcome {
                self.0.set(self.0.get() + 1);
                ProbeOutcome::Exited { code: Some(0), output: "Python 3.9.6\n".into() }
            }
        }
        let d = crate::testing::temp("old");
        let python = d.join("python");
        std::fs::write(&python, b"").unwrap();
        std::fs::set_permissions(&python, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let calls = Rc::new(Cell::new(0));
        let lookup = Lookup { path: Some(d.into_os_string()), cwd: std::env::temp_dir(), startup: Vec::new() };
        let reg = Registry::new(Rc::new(Config::default()), Box::new(Old(calls.clone())), lookup, ProbeCache::off());
        for _ in 0..3 {
            let Err(crate::runtime::error::Flow::Error(e)) = reg.resolve_tag("py") else { panic!("too old") };
            assert_eq!(&*e.kind, "LangNotFoundError");
        }
        assert!(!reg.engine_available("python"));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn an_escape_in_a_custom_languages_command_names_its_key() {
        // 18.5, DOCS 14: "tools\new" in a TOML "…" holds a line break: what to write, for the key it is in.
        let d = crate::testing::temp("customescape");
        let toml = r#"[lang.r1]
run = ["tools\new", "{file}"]
[lang.b1]
build = ["tools\new", "{file}", "{out}"]
[lang.a1]
adapter = ["tools\new"]
"#;
        std::fs::write(d.join("v2.toml"), toml).unwrap();
        let cfg = crate::config::load(&d).unwrap();
        let reg = Registry::new(Rc::new(cfg), Box::new(Counting(Rc::default())), Lookup::default(), ProbeCache::off());
        for (tag, key) in [("r1", "run"), ("b1", "build"), ("a1", "adapter")] {
            let nf = reg.resolve_custom(reg.canonical(tag).unwrap()).unwrap_err();
            assert!(nf.message.ends_with(&format!("write the path with / or in single quotes, as in {key} = [\"a/new\", …]")), "{}", nf.message);
        }
    }

    #[test]
    fn a_custom_languages_program_that_is_there_says_why_it_cant_run() {
        // 7.4: a script of one's own without its x bit isn't "not found"; what a `#!` line or a compiled program needs is
        // chmod +x, and any other file the program that runs it, as sh would read it once it is marked.
        use std::os::unix::fs::PermissionsExt;
        let d = crate::testing::temp("unmarked");
        std::fs::create_dir_all(d.join("folder")).unwrap();
        let toml: String = ["tool.sh", "a tool.py", "elf", "plain.py", "folder", "marked", "gone.sh"]
            .iter()
            .zip('a'..)
            .map(|(name, tag)| format!("[lang.x{tag}]\nrun = [\"./{name}\", \"{{file}}\"]\n"))
            .collect();
        std::fs::write(d.join("v2.toml"), toml).unwrap();
        for (name, start, mode) in [
            ("tool.sh", &b"#!/bin/sh\n"[..], 0o644),
            ("a tool.py", b"#!/usr/bin/env python3\n", 0o600),
            ("elf", b"\x7fELF\x02\x01", 0o644),
            ("plain.py", b"import sys\n", 0o644),
            ("marked", b"#!/bin/sh\n", 0o755),
        ] {
            std::fs::write(d.join(name), start).unwrap();
            std::fs::set_permissions(d.join(name), PermissionsExt::from_mode(mode)).unwrap();
        }
        let reg = Registry::new(Rc::new(crate::config::load(&d).unwrap()), Box::new(Counting(Rc::default())), Lookup::default(), ProbeCache::off());
        let resolve = |tag: &str| reg.resolve_custom(reg.canonical(tag).unwrap());
        let (at, declared) = (d.display(), format!("(language declared in {}/v2.toml)", d.display()));
        for (tag, name, why, fix) in [
            ("xa", "tool.sh", "isn't marked as a program", format!("; mark it once with chmod +x {at}/tool.sh")),
            ("xb", "a tool.py", "isn't marked as a program", format!("; mark it once with chmod +x \"{at}/a tool.py\"")),
            ("xc", "elf", "isn't marked as a program", format!("; mark it once with chmod +x {at}/elf")),
            ("xd", "plain.py", "isn't marked as a program and has no #! line", format!("; run it through its program: PROGRAM {at}/plain.py …")),
            ("xe", "folder", "is a folder, not a program", String::new()),
        ] {
            let nf = resolve(tag).unwrap_err();
            assert_eq!(nf.message, format!("'{at}/{name}' {why} {declared}{fix}"));
            // Doctor's row: broken, with the program and where it was set.
            assert_eq!((nf.status, nf.command, nf.from.as_deref()), (Status::Broken, Some(format!("{at}/{name}")), Some("v2.toml")));
        }
        assert!(resolve("xf").is_ok());
        let gone = resolve("xg").unwrap_err();
        assert_eq!((gone.message, gone.status, gone.command), (format!("'{at}/./gone.sh' not found {declared}"), Status::Missing, None));
    }

    #[test]
    fn has_lang_never_errors() {
        let (reg, _) = registry(Some(OsString::new()));
        for tag in ["py", "js", "ts", "lua", "", "@py", "PY"] {
            assert!(!reg.engine_available(tag), "{tag}");
        }
    }

    #[test]
    fn successes_are_memoized_too() {
        let d = crate::testing::temp("memo");
        let node = d.join("node");
        std::fs::write(&node, b"").unwrap();
        std::fs::set_permissions(&node, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let (reg, calls) = registry(Some(d.into_os_string()));
        for tag in ["js", "javascript", "ts", "js"] {
            assert!(reg.engine_available(tag), "{tag}");
        }
        assert!(reg.resolve_tag("js").is_ok());
        assert_eq!(calls.get(), 1, "resolution is memoized per id, successes too (7.1)");
    }
}
