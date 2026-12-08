//! Command-line parsing (INTERNALS 19.1).
//!
//! `v2 FILE [ARGS...]`, `v2 check FILE`, `v2 build [--ape] FILE`, `v2 doctor`, `v2 cache clean`,
//! `v2 --version`, `v2 --help`. `--version` and `--help` (or `-h`) are the only flags, and only as
//! the first word (`--ape` is `v2 build`'s). A first word that is exactly `check`, `build`,
//! `doctor` or `cache` is a subcommand; any other word is the script, and everything after it
//! goes to `args()` untouched.

mod entry;
pub use entry::{entry_error, foreign_file_note, shell_word};

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    /// `v2 FILE [ARGS...]`
    Script { file: String, args: Vec<String> },
    /// `v2 check FILE`
    Check { file: String },
    /// `v2 build [--ape] FILE`
    Build { file: String, ape: bool },
    /// `v2 doctor`
    Doctor,
    /// `v2 cache clean`
    CacheClean,
}

/// A usage error: printed to stderr, exit code 2.
#[derive(Debug, PartialEq)]
pub struct UsageError(pub String);

pub const HELP: &str = "\
V2: one script, every language.

Usage:
  v2 FILE [ARGS...]   run a script; ARGS become args()
  v2 check FILE       check a script's V2 syntax without running anything
  v2 build FILE       compile a script into one program (--ape: one file for every OS)
  v2 doctor           show whether Python and Node.js were found, and where
  v2 cache clean      delete V2's caches (~/.v2/cache); not built yet
  v2 --version        print the version
  v2 --help           print this help

Docs: README.md and DOCS.md, at https://github.com/SirOxygenFish/v2-language

Exit codes:
  0    success
  1    uncaught error or SyntaxError; v2 check found an error
  2    usage or configuration error
  3    a required engine is missing
  130  interrupted (Ctrl+C, or told to stop); finally blocks don't run, engines are stopped
       (Linux and macOS: v2 ends by the signal, which a shell shows as 128 + its number)
  141  the output's reader went away (v2 x.v2 | head)
  101  internal error in V2 itself (a bug, please report it)
";

pub fn version_line() -> String {
    format!("v2 {} (VEP/1)", env!("CARGO_PKG_VERSION"))
}

/// DOCS 2's loop that checks every `.v2` file of a folder: PowerShell's on Windows (cmd and
/// PowerShell don't expand `*`), the shell's in Git Bash (`MSYSTEM` is set) and elsewhere (19.1).
fn check_loop() -> &'static str {
    if cfg!(windows) && std::env::var_os("MSYSTEM").is_none() {
        "loop in PowerShell: $ok = 0; Get-ChildItem *.v2 | ForEach-Object { v2 check $_.Name; if ($LASTEXITCODE -ne 0) { $ok = 1 } }"
    } else {
        "loop in the shell: ok=0; for f in *.v2; do v2 check \"$f\" || ok=1; done"
    }
}

/// Parse the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Command, UsageError> {
    let Some(word) = args.first() else {
        return Err(UsageError("no script given: run one with `v2 FILE`, for example `v2 hello.v2`".into()));
    };
    let rest = &args[1..];
    match word.as_str() {
        // `-h` is help too, as nearly every command has it; the other spellings say what to type.
        "--help" | "-h" | "--version" => match rest {
            [] if word == "--version" => Ok(Command::Version),
            [] => Ok(Command::Help),
            [extra, ..] => Err(UsageError(format!("unexpected argument `{extra}` after `v2 {word}`"))),
        },
        "-help" | "-?" | "--h" | "-H" => Err(UsageError(format!("unknown flag `{word}` (did you mean `--help`?)"))),
        "-v" | "-V" | "-version" | "--v" => Err(UsageError(format!("unknown flag `{word}` (did you mean `--version`?)"))),
        "-" => Err(UsageError("V2 doesn't read a script from standard input: save it as a .v2 file and run v2 FILE".into())),
        "--" => Err(UsageError("unknown flag `--`: to run a file whose name starts with -, write v2 ./-name.v2".into())),
        s if s.starts_with('-') => Err(UsageError(format!("unknown flag `{s}`"))),
        // `--help` after a command is a request for help, not a file or a typo.
        "check" | "build" | "doctor" | "cache" if rest.first().is_some_and(|w| w == "--help" || w == "-h") => Ok(Command::Help),
        "build" => {
            let ape = rest.iter().any(|w| w == "--ape");
            let files: Vec<&String> = rest.iter().filter(|w| *w != "--ape").collect();
            match files[..] {
                [file] if rest.iter().filter(|w| *w == "--ape").count() <= 1 => Ok(Command::Build { file: file.clone(), ape }),
                [] => Err(UsageError("`v2 build` needs a FILE".into())),
                [file] => Err(UsageError(format!("unexpected argument `--ape` after `v2 build --ape {file}`"))),
                [_, extra, ..] => Err(UsageError(format!("unexpected argument `{extra}` after `v2 build FILE`: it builds one script"))),
            }
        }
        "check" => match rest {
            [file] => Ok(Command::Check { file: file.clone() }),
            [] => Err(UsageError("`v2 check` needs a FILE".into())),
            // Several scripts: a shell that expanded `*.v2` (19.1).
            [_, extra, ..] if rest.iter().all(|f| f.to_ascii_lowercase().ends_with(".v2")) => {
                Err(UsageError(format!("unexpected argument `{extra}` after `v2 check FILE`: it checks one file; to check several, {}", check_loop())))
            }
            [_, extra, ..] => Err(UsageError(format!("unexpected argument `{extra}` after `v2 check FILE`"))),
        },
        "doctor" => match rest {
            [] => Ok(Command::Doctor),
            [first, ..] => Err(UsageError(format!("unexpected argument `{first}` after `v2 doctor`"))),
        },
        "cache" => match rest {
            [sub] if sub == "clean" => Ok(Command::CacheClean),
            [sub, extra, ..] if sub == "clean" => Err(UsageError(format!("unexpected argument `{extra}` after `v2 cache clean`"))),
            [] => Err(UsageError("`v2 cache` needs a subcommand: `v2 cache clean`".into())),
            [other, ..] => Err(UsageError(format!("unknown cache command `{other}` (the only one is `v2 cache clean`)"))),
        },
        file => Ok(Command::Script { file: file.to_string(), args: rest.to_vec() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Command, UsageError> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn cmd(args: &[&str]) -> Command {
        p(args).unwrap()
    }

    #[test]
    fn script_and_args_untouched() {
        assert_eq!(
            cmd(&["main.v2", "--no-cache", "x"]),
            Command::Script { file: "main.v2".into(), args: vec!["--no-cache".into(), "x".into()] }
        );
    }

    #[test]
    fn subcommand_words_are_exact() {
        assert_eq!(cmd(&["./doctor"]), Command::Script { file: "./doctor".into(), args: vec![] });
        assert_eq!(cmd(&["run", "a"]), Command::Script { file: "run".into(), args: vec!["a".into()] });
        assert_eq!(cmd(&["doctor"]), Command::Doctor);
        assert_eq!(cmd(&["check", "x.v2"]), Command::Check { file: "x.v2".into() });
        assert_eq!(cmd(&["cache", "clean"]), Command::CacheClean);
    }

    #[test]
    fn help_and_version() {
        assert_eq!(cmd(&["--help"]), Command::Help);
        assert_eq!(cmd(&["--version"]), Command::Version);
        assert_eq!(cmd(&["main.v2", "--help"]), Command::Script { file: "main.v2".into(), args: vec!["--help".into()] });
        // Right after a command, `--help` is help; `--version` there is an ordinary argument.
        assert_eq!(cmd(&["doctor", "--help"]), Command::Help);
        assert_eq!(cmd(&["check", "--help"]), Command::Help);
        assert_eq!(cmd(&["check", "--version"]), Command::Check { file: "--version".into() });
        // Nothing may follow them.
        assert_eq!(p(&["--version", "x"]).unwrap_err().0, "unexpected argument `x` after `v2 --version`");
        assert_eq!(p(&["--help", "x"]).unwrap_err().0, "unexpected argument `x` after `v2 --help`");
    }

    #[test]
    fn usage_errors() {
        assert!(p(&[]).is_err());
        assert_eq!(p(&["--frobnicate", "x.v2"]).unwrap_err().0, "unknown flag `--frobnicate`");
        assert_eq!(p(&["--engine", "py=x", "x.v2"]).unwrap_err().0, "unknown flag `--engine`");
        assert_eq!(p(&["--no-cache", "x.v2"]).unwrap_err().0, "unknown flag `--no-cache`");
        assert_eq!(p(&["doctor", "py"]).unwrap_err().0, "unexpected argument `py` after `v2 doctor`");
        assert!(p(&["check"]).is_err());
        assert!(p(&["check", "a", "b"]).is_err());
        assert!(p(&["cache"]).is_err());
        assert!(p(&["cache", "nuke"]).is_err());
        assert_eq!(p(&["cache", "clean", "x"]).unwrap_err().0, "unexpected argument `x` after `v2 cache clean`");
        assert_eq!(p(&[]).unwrap_err().0, "no script given: run one with `v2 FILE`, for example `v2 hello.v2`");
        assert_eq!(cmd(&["-h"]), Command::Help);
        assert_eq!(p(&["-H"]).unwrap_err().0, "unknown flag `-H` (did you mean `--help`?)");
        assert_eq!(p(&["-V"]).unwrap_err().0, "unknown flag `-V` (did you mean `--version`?)");
        assert!(p(&["--", "x.v2"]).is_err());
        assert_eq!(p(&["-"]).unwrap_err().0, "V2 doesn't read a script from standard input: save it as a .v2 file and run v2 FILE");
        assert_eq!(p(&["--", "x.v2"]).unwrap_err().0, "unknown flag `--`: to run a file whose name starts with -, write v2 ./-name.v2");
    }
}
