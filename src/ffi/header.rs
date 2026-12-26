//! `#include` in an `extern` body (INTERNALS 16.11): the headers read through the C preprocessor
//! of the `c` engine (15.7), kept in the build cache until a file they read changes.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;

use super::cdecl::{tokenize, CT};
use crate::build::cache;

/// What the preprocessor printed for `lines` (the body's `#include` and `#define` lines), run in
/// `dir` (the `.v2` file's folder), so `"local.h"` is found there whatever the current folder,
/// with the user's `flags` for C, then the headers' `constants`; or why it couldn't, and what to do.
pub(crate) fn preprocess(compiler: &[OsString], flags: &[String], lines: &[std::rc::Rc<str>], dir: &Path) -> Result<String, (String, Option<String>)> {
    let mut argv: Vec<OsString> = compiler.to_vec();
    argv.extend(["-E", "-dD", "-I"].map(OsString::from));
    argv.push(dir.as_os_str().to_os_string());
    argv.extend(flags.iter().map(OsString::from));
    // (After the flags: a library among them is no C text, and clang warns that nothing links it.)
    argv.extend(["-w", "-x", "c", "-"].map(OsString::from));
    let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut key = Vec::new();
    for a in &argv {
        key.extend_from_slice(a.as_encoded_bytes());
        key.push(0);
    }
    key.extend_from_slice(input.as_bytes());
    let entry = cache::root().map(|r| r.join("headers").join(format!("{}.i", &cache::sha256_hex(&key)[..32])));
    if let Some(text) = entry.as_deref().and_then(|e| cached(e, dir)) {
        return Ok(text);
    }
    // Diagnostics in English, whatever the user's locale (15.7).
    let env = [(OsString::from("LC_ALL"), OsString::from("C"))];
    let done = crate::engines::process::run_captured_as(&argv, None, Some(dir), &env, None, Some(input.into_bytes())).map_err(|e| (e.message, None))?;
    crate::engines::process::stop_if_interrupted();
    let out = constants(&String::from_utf8_lossy(&done.stdout));
    if !done.status.success() {
        let err = String::from_utf8_lossy(&done.stderr);
        // `<stdin>:1:10: fatal error: sqlite3.h: No such file or directory`: its message.
        let first = err.lines().find(|l| l.contains("error")).unwrap_or(err.lines().next().unwrap_or(""));
        let why = first.split_once("error: ").map_or(first, |(_, m)| m).trim().to_string();
        let hint = why
            .contains("No such file")
            .then(|| "install the library's development files (on Debian and Ubuntu its -dev package, as in libsqlite3-dev), or write the declarations in the body; for headers in a folder of their own: flags = [\"-I/usr/include/cairo\"] under [lang.c] in v2.toml".to_string());
        return Err((format!("cannot read the headers: {why}"), hint));
    }
    if let Some(entry) = entry {
        store(&entry, &out, dir);
    }
    Ok(out)
}

/// The preprocessor's output without its `#define` and `#undef` lines, and after it a line `#define NAME
/// TEXT` for each macro that may be a constant, other macros in it written out: C's own names
/// (`__…`) and the compiler's go, as do those with parameters and those that need a function.
fn constants(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut macros: HashMap<&str, &str> = HashMap::new();
    let (mut names, mut own) = (Vec::new(), false);
    for line in text.lines() {
        if let Some(def) = line.strip_prefix("#define ") {
            let (name, value) = def.split_at(def.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(def.len()));
            if value.starts_with(' ') {
                macros.insert(name, value.trim());
                if own && !name.starts_with("__") {
                    names.push(name);
                }
            } else {
                macros.remove(name);
            }
        } else if let Some(name) = line.strip_prefix("#undef ") {
            macros.remove(name.trim());
        } else {
            if let Some((_, file)) = line.split_once(" \"").filter(|_| line.starts_with("# ")) {
                own = !file.starts_with('<') || file.starts_with("<stdin>");
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    names.sort_unstable();
    names.dedup();
    for name in names {
        let mut value = String::new();
        if macros.get(name).is_some_and(|text| written_out(text, &macros, 0, &mut value).is_some()) {
            out.push_str(&format!("#define {name} {value}\n"));
        }
    }
    out
}

/// `text` with the macros in it written out, at the end of `out`; `None` when it can't be a constant.
fn written_out(text: &str, macros: &HashMap<&str, &str>, depth: u32, out: &mut String) -> Option<()> {
    if depth == 32 || out.len() > 4096 {
        return None; // `#define A B` and `#define B A`
    }
    let toks = tokenize(text);
    let mut from = 0;
    for (i, t) in toks.iter().enumerate() {
        out.push_str(&text[from..t.lo]);
        from = t.hi;
        match t.kind {
            CT::Ident(w) => match macros.get(w).filter(|m| **m != w) {
                Some(m) => {
                    out.push(' ');
                    written_out(m, macros, depth + 1, out)?;
                    out.push(' ');
                }
                None if toks.get(i + 1).is_some_and(|n| n.kind == CT::Punct('(')) => return None,
                None => out.push_str(w),
            },
            CT::Int | CT::Literal => out.push_str(&text[t.lo..t.hi]),
            CT::Punct(c) if "()*/%+-<>=!&^|?:~.".contains(c) => out.push(c),
            _ => return None,
        }
    }
    Some(())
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
    /// Macros in a macro are written out as C does, not by their values.
    #[test]
    fn constants_are_written_out_after_the_text() {
        let text = "# 0 \"<built-in>\"\n#define linux 1\n#define __INT_MAX__ 0x7f\n# 1 \"/usr/include/a.h\" 1\n#define ONE 1 + 2\n#define SIX ONE * 2\n#define MAX __INT_MAX__\nint f(void);\n\
            #define GONE 5\n#undef GONE\n#define AGAIN 1\n#undef AGAIN\n#define AGAIN 2\n#define EMPTY\n#define CALL(x) x\n#define USES CALL(1)\n#define __hidden 3\n#define LOOP POOL\n#define POOL LOOP\n\
            #define SELF SELF\n#define CODE do { } while (0)\n#define TEXT \"a # b\"\n# 1 \"<stdin>\" 2\n#define MINE 7\n";
        assert_eq!(
            super::constants(text),
            "# 0 \"<built-in>\"\n# 1 \"/usr/include/a.h\" 1\nint f(void);\n# 1 \"<stdin>\" 2\n#define AGAIN 2\n#define MAX  0x7f \n#define MINE 7\n#define ONE 1 + 2\n#define SELF SELF\n#define SIX  1 + 2  * 2\n#define TEXT \"a # b\"\n"
        );
    }

    #[test]
    fn line_markers_name_the_files_read() {
        let text = "# 0 \"<stdin>\"\n# 1 \"/usr/include/sqlite3.h\" 1 3 4\nint f(void);\n# 2 \"/usr/include/stdarg.h\" 1\n# 5 \"/usr/include/sqlite3.h\" 2\n# 1 \"local.h\" 1\n";
        let dir = std::path::Path::new("/home/me/script");
        assert_eq!(super::read_files(text, dir), vec!["/usr/include/sqlite3.h", "/usr/include/stdarg.h", "/home/me/script/local.h"]);
    }
}
