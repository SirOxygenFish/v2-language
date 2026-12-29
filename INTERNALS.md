# V2 Internals — how everything works

> **V2 runs on Linux on x86-64** (v0.1.0-alpha.2 was the last build for Windows and macOS; `main.rs` refuses to build for anything else). [`DOCS.md`](DOCS.md) defines what V2 does and this file how it works: the rules the code keeps, the formats, the limits and where each part lives. Where the two disagree, DOCS.md wins and this file is fixed. Each step's history is in `git log`.

## Contents

- [0. Principles](#0-principles)
- [1. Architecture and crate layout](#1-architecture-and-crate-layout)
- [2. Source, spans and diagnostics](#2-source-spans-and-diagnostics)
- [3. Lexer](#3-lexer)
- [4. Grammar and AST](#4-grammar-and-ast)
- [5. Host runtime](#5-host-runtime)
- [6. Program execution and modules](#6-program-execution-and-modules)
- [7. Engine registry and resolution](#7-engine-registry-and-resolution)
- [8. Sessions and worker lifecycle](#8-sessions-and-worker-lifecycle)
- [9. The VEP/1 protocol](#9-the-vep1-protocol)
- [10. Codec and marshaling](#10-codec-and-marshaling)
- [11. Handles](#11-handles)
- [12. Block execution](#12-block-execution)
- [13. Import resolution and routing](#13-import-resolution-and-routing)
- [14. Built-in adapters](#14-built-in-adapters)
- [15. Compiled blocks: the build bridge](#15-compiled-blocks-the-build-bridge)
- [16. Native FFI layer](#16-native-ffi-layer)
- [17. Custom engines](#17-custom-engines)
- [18. Configuration](#18-configuration)
- [19. CLI, doctor and check](#19-cli-doctor-and-check)
- [20. Security model](#20-security-model)
- [21. Failure-mode matrix](#21-failure-mode-matrix)
- [22. Testing and conformance](#22-testing-and-conformance)
- [23. Built programs (`v2 build`)](#23-built-programs-v2-build)

---

## 0. Principles
"ch. N" and "N.M" refer to this file; "DOCS N" to DOCS.md.
### 0.1 Rules
- **One semantics.** The walker (`runtime/interp.rs`) defines V2 and can run all of it. Register code (5.12) and machine code (5.13) must match it in output, errors, traces, release order and collector pacing.
- **Polyglot first.** Crossing quality (exact numbers, handles over lossy copies, mapped lines) beats host convenience.
- **Fail loudly.** Every unsupported case raises a listed kind (5.9) with a location. Never warn and go on, skip a block, strip a directive, drop named args or make up a value; what can't cross becomes a handle or an error. Only `env`, `args` and child output decode UTF-8 leniently.
- **One codec**: data leaving the process goes through `codec/` (ch. 10); adapters speak VEP/1 (ch. 9).
- **Spans everywhere**: a thrown error without a location is a bug. **Explicit tables** (7.2, 3.8, ch. 10, 16.4, error kinds), each walked by a test.
- **Data, never source**: V2 values never enter foreign code.
- **Machine-independent syntax**: lexing and parsing read no config, environment or toolchain.
- **Nothing in the project**: a run's files go in one private run dir, removed at every exit that V2 makes itself (20.3), V2's caches in `~/.v2/cache`; only `v2 build` writes beside the script (ch. 23).

---

## 1. Architecture and crate layout
One binary crate (edition 2021, stable Rust) for Linux on x86-64; CI: 22.5.
### 1.1 Processes and run pipeline
- **v2**: main thread (argv, config, watchdog, interrupt handler; joins the interpreter); interpreter thread (`syntax` -> `runtime::interp` -> `engines::units` -> `session` + `vep` | `runonly` | `build` + `ffi`); watchdog thread (8.5, 6.5).
- **Workers**, one per bridged engine, started at first need (12.7): `py.py`, `js.js` (`@js`, `@ts`), `lua.lua`, custom adapters.
- **Per-use children**: run engines, compiled programs, `exec`, compilers, probes. All follow 8.3.
### 1.2 Module map
`main.rs` (threads, run-dir guard, exits), `sys.rs` (system calls), `alloc.rs` (the program's allocator, 5.1), `cli/`, `config/`, `doctor/`; `syntax/` (`span`, `token`, `lexer`, `scan`, `setters`, `directives`, `parser`, `check`, `resolve`, `ast`); `runtime/` (`value`, `env`, `interp` + `interp/compile`, `vm`, `machine`; `jit`, `call`, `ops`, `methods`, `strings`, `builtins`, `error`, `module`, `parallel`); `codec/`; `engines/` (`process` owns every child, the watchdog and 6.5; `spec`, `registry`, `resolve`, `session`, `vep`, `units`, `imports`, `handles`, `traces`, `runonly`); `adapters/` (embedded with `include_str!`); `build/` (ch. 15, 23); `ffi/` (ch. 16).

`unsafe` is denied in the crate (`unsafe_code`) but in what has an `#[allow(unsafe_code)]` with the reason beside it: `sys`, `alloc`, `runtime/`'s `value`, `env`, `jit`, `vm` and `machine`, `ffi/`'s `call`, `callback`, `crash` and `mem`, `build/carried`, the ptrace of `build/trial`, and single functions. Each block says why it is right (`clippy::undocumented_unsafe_blocks`). `sys.rs` has the system calls that std lacks or makes another way, as safe functions; a signal handler, and a new process before its `exec`, may call only those that are marked async-signal-safe. `fork` isn't there: what may run after it depends on the locks of every thread (`runtime/parallel.rs`, `build/trial.rs`).
### 1.3 Threads
- **Main.** Reads the config (18), as the interpreter's stack goes by its recursion limit (`stack_for`): 256 MiB up to 10,000 calls, 1 GiB up to 40,000, else 4 GiB; where the system refuses one, a quarter of it, down to 16 MiB; under `RLIMIT_AS` none above a quarter of it but the last (`stack_cap`), and glibc's `M_ARENA_MAX` is 1. No thread: `v2: cannot start the interpreter thread: <why>`, exit 1. SIGXFSZ is ignored; children get the default.
- **Interpreter.** The only thread that touches `Value` and, while the program runs, session pipes and native libraries. It starts every child but `v2 build`'s compilers and trial run, and serves worker and native callbacks while it waits (9.7, 15.9); host functions called from native code use `catch_unwind`.
- **Helpers**, all through `process::spawn_helper`, which blocks the interrupts in them: they write what `Out` has held for 100 ms (5.10) or holds at an interrupt (6.5), copy children's pipes, read the workers' last output (8.7), and for `v2 build` start the compilers and the trial run and compress what is packed.
- **Watchdog.** Kills child trees at deadlines; runs the interrupt path and Ctrl+Z (6.5).
### 1.4 Dependencies
`serde_json` (`preserve_order`, `float_roundtrip`, `unbounded_depth`), `serde` (traits), `toml`, `indexmap`, `libloading`, `libffi` (vendored: needs a C compiler), `sha2`, `unicode-normalization`, `libc`. No async, CLI, regex or `rand` crate.

---

## 2. Source, spans and diagnostics
### 2.1 Source files
`SourceFile { path, display, text, line_starts }` in a `SourceMap`; `FileId` 0 is the entry, then its `import "…"` files depth-first, then files met at run time. `path` (`fs::canonicalize`) is the dedupe key and what adapters get. `display` (`e.file`) is relative with `/` under the cwd (unless it is `/`), else absolute. Every path V2 prints goes through `span::shown_path` (controls, bidi and `is_stand_in` characters escaped). Only V2 source files are in the map, whatever their extension.
### 2.2 Spans
`Span { file, lo, hi, line, col }`: bytes of the normalized text; 1-based `line`/`col` of `lo`, `col` in scalar values (a tab is 1). The caret is at the operator, the callee's last name (else `(`), `[`, the member name, `throw`, the block's `@tag`, the failing `import` or `@import` item, or the offending token. `throw` sets span and trace only when empty.
### 2.3 Unit locations
`UnitLoc { body_first_line, body_col, dedent_width, line_count, kept, escaped }` per block (4.4). Adapters compile a unit under the `.v2` path with line offset `body_first_line - 1`; directive lines are blanked, never removed. `UnitLoc::col`: line 1 -> `body_col + fcol - 1`; a `kept` line -> `fcol`; else `dedent_width + fcol`; `escaped` lines +1 after the `@`; no column -> the first non-blank one (on line 1 from `body_col` on). Of the reporting engine's blocks that cover the line, the one that runs wins, else the first.
### 2.4 Diagnostics
```text
<file>:<line>:<col>: <Type>: [<foreign_type>: ]<first message line>
    <source line, leading whitespace removed>
    <spaces>^
    <other message lines, indented 4>
  note: <text> (<file>:<line>:<col>)
  hint: <text>
  at <frame>
  caused by: <Type>: [<foreign_type>: ]<first message line of the cause>
    at <frame of the cause>
```
- Location: the span; a `ForeignError`'s innermost mapped foreign frame, else its call site; none: `v2: <Type>: …`.
- `builtins::start_line` first ends a line the program left open (`same_stream` when fds 1 and 2 are one file).
- Excerpt: a tab prints as a space, C0 controls and DEL as Control Pictures, C1 controls as U+FFFD, bidi characters escaped; the caret goes by terminal columns (`error.rs` `columns`); lines over 120 chars are windowed with `...`.
- `hint` is never part of `e.message`. Another language's spelling gets a `parser.rs` `habit` hint. A misspelled keyword is the error itself, at the word (``expected a keyword, found name `whlie` ``, hint `did you mean 'while'?`: `misspelled`), where it starts a statement or follows a body's `}`, the file has it nowhere as a name (inside a statement, called on a line of its own, in a text's `${…}`), and with the keyword in its place the parser gets past that line and the word's own `{ … }`. One letter is a name; `let` and `const` need the `=` or `:` after the name (or the word their letters: `lte x`), `if` and `while` more than a text (`it("adds") {`); for `white(x) {` the hint names both readings, `while` and a function without its `func`.
- Message lines, detail, notes, hint, frames and causes print through `span::shown_text` (v2rt `v2_shown_text`): control and bidi characters escaped as in `shown_path`, line breaks and tabs kept; an error's type through `shown_path`. `e.type` and `e.message` stay raw.
- `caused by:` 8 levels. Repeated frames fold (`  ... the frame above repeated N more times`); past 100 lines: 50, `  ... N frames omitted`, 20.
### 2.5 Frames and messages
Trace entries: `parse_port (main.v2:4)`, `func@main.v2:7 (main.v2:7)`, `main.v2:10`, `ratio (main.v2:3, in @py risky)`, `mean (/usr/lib/python3.12/statistics.py:430, in py)`. Parse errors read `expected <what>, found <token>`. Messages start lower-case, have no final period, put names in `'…'` and never show Rust `Debug`.

---

## 3. Lexer
### 3.1 Input
A non-UTF-8 path: exit 2. Invalid UTF-8 text: an error at the first bad byte (`span::not_utf8_message`). One leading U+FEFF is dropped; CRLF and CR become LF. The file is lexed whole before parsing.
### 3.2 Tokens
Keywords: DOCS 18; after `.` or `?.` a keyword is a name. Operators match longest first; `& | ^ ~ << >>` are `V2 has no bitwise operators`. A `|` after a value doesn't end the lexing: the first error in the file is told, the parser's too, as in `let x: str | null`. Pasted characters are named by `lexer::shown_char`. Identifiers: `_` or `char::is_alphabetic`, then those or ASCII digits; no normalization. A `#!` first line is skipped. A `//` right after an operand that doesn't start its statement, with one space at most on either side, then a number and nothing but numbers and signs to the line's end or a `}`, is an error, not a comment: `let m = n // 2`, `if n // 2 == 3 {` (`floor_division`). After a number only a sum counts: `5 > 2 // 5 > 2` is a remark. `n //= 2` is an error too, unless `n` is a dict's key or an import's name, or the next line goes on with a `.`. Comments are `n // half`, `n // 2 == half`, `5 // 3 retries`, `5 // 1: fast`, `print(x) // 2` and every `//` in an import. Where such a comment holds the end of a bracket or a body's `{`, the error about that has the hint `` `//` starts a comment; integer division is div(a, b) ``.
### 3.3 Where statements end
Bracket stack: `Paren`, `BlockArgs` (a block head's `( … )`), `Bracket`, `Dict`, `Body`, `Interp`. A `{` is a Body brace after `)`, `]`, `}`, `=>`, a name, a literal, `else`, `try`, `catch` or `finally`, except after the names `lang NAME` (4.1's `lang`, whose entries are a dict's); else a Dict brace.

A line break is one `Newline` unless: (1) the top is `Paren`, `BlockArgs`, `Bracket`, `Dict` or `Interp`; (2) the previous token is `,` `=>` `=` `+=` `-=` `*=` `/=` `%=` `+` `-` `*` `/` `%` `**` `==` `!=` `<` `>` `<=` `>=` `&&` `||` `??` `?` `:` `!` `.` `?.` `..` `...` `in` `not` `as` `from`; (3) the next code line starts with `.` (not `..`) or `?.`. `Newline`s before `elif`, `else`, `catch`, `finally` are skipped. A body `{` must be on its header's line.

A bracket that closes nothing (`` unmatched `}` ``) ends the lexing, but the error told is the first one of the statements before it, if they have one that nothing after them could take back (`parser::error_before_end`): `if x > 2` without its `{`. So too for a missing `{`, and nothing else, where a `}` meets the `(` or `[` around that code: ``found `}` but `(` opened at 2:16 is still open`` in `xs.map(x => { if x > 2 … })`. An error before a bracket that closes nothing has the note `` this `}` closes nothing ``, and no hint at a `,`, `=>`, `elif`, `else` or `catch` right after the same bracket, which is likely the one too many: `max(len("ab")), 3)`. Right before a `=>` the bracket alone is told: `(a, b)) => a`. After a block or an `extern` that ended early, at a `{` missing in its code or a `}` too many, V2 reads the rest of that code as its own: the error has the note `the @js block ended here`, and no hint. A block did (`ended_early`) if an `@export` or `@import` comes after it, or, unless it is one line of code, if its `}` stands further in or out than its first line, or the error, with a hint, is in the first statement after it and that stands as far in as the block's code.
### 3.4 Numbers
DOCS 3.2. Above 2^63: `integer literal does not fit in 64 bits`; 2^63 only under unary minus. Floats: `lexer::parse_float` (5.10); ±inf is an error. The parser makes a minus right before a number part of it (`-1` is a literal, `-2 ** 2` isn't one).
### 3.5 Strings and bytes
DOCS 3.5. Triple-quoted escapes decode after dedent. In a `"…"` or `"""…"""` string (not `'…'`, `r`, `b`), `${` lexes recursively on a fresh stack; a string with one is an `FStr` token, else a `Str`. The only format is `:.Nf` (N ≤ 99). One without its `}` is `` `${` is never closed `` at the `${`, not a mistake in what the lexer read past the string's end: the first quote right after a value (`text_end`), else the quote or line on which lexing stopped (`unclosed`). `'''`: `V2 has no ''' strings`. An `f` prefix: `strings fill in ${...} by themselves now: drop the f`.
### 3.6 The `@` sigil
`@TAG` after `from`, `import` or `@import` is a selector (`AtTag`); elsewhere a `BlockHead`. A `{` after `import` is a dict brace, as after `@import`. Tags aren't checked here: unknown ones raise `UnknownLangError` when reached.
### 3.7 Block heads and raw bodies
The `{` or fence (N ≥ 3 backticks) ends the header's last line. The profile scanner (3.8) finds the `}`. **C1**: a multi-line body's `}` starts its line (`@py block closes at a } that does not start its line`). **C2**: after it, only blank, a comment, or `)`, `]`, `}`, `,`, `;` (`unexpected text after the } that closes the @py block`). A fence ends at a line of exactly N backticks; its body is never scanned for its end. EOF first: `@py block is never closed`. C1, C2 and a brace body never closed hint at the fence form (a C1 `}` that ends its line: `put the } that ends the block on a line of its own`), but never for `extern`, which has none. Checked before C1: code after the `{` of a multi-line block is `a multi-line block starts on the line after its {`.
### 3.8 Scanning profiles
By tag text only (`syntax/scan`; an alias, 7.3, as the tag it stands for): Python; CLike (Js, C, C++, Rust, Zig, Go); Lua; Plain (other tags; every brace counts). The scanner counts braces and skips each language's comments, strings, chars, raw strings, templates and Js regex literals. Each line records whether it starts in code (`RawBody.starts_in_code`).
### 3.9 `extern` bodies
Scanned as C under C1 and C2, no fence; parsed by `ffi::cdecl` at parse time (16.3), or when the statement first runs if it has preprocessor lines (16.11).

---

## 4. Grammar and AST
### 4.1 Grammar
`SEP` is `Newline` or `;`; `RAW` is a block or `extern` body; `WORD` is a NAME or a keyword; `expr` and `primary`: 4.2, DOCS 3. What isn't here is as DOCS 18 has it.
```ebnf
program = stmts EOF ;  body = "{" stmts "}" ;  stmts = { SEP } { statement ( SEP { SEP } | &"}" | &EOF ) }
statement = let | const | if | while | for | "break" | "continue" | return | throw | try | func
  | import | extern | lang | block | expr [ ( "=" | "+=" | "-=" | "*=" | "/=" | "%=" ) expr ]
extern = "extern" STRING [ "as" NAME ] RAW
selector = AT_TAG [ "." NAME ] | NAME | NAME "." segment { "." segment } | "v2"
block = BLOCK_HEAD [ "(" [ block_arg { "," block_arg } [ "," ] ] ")" ] RAW ;  block_arg = NAME [ ":" expr ]
postfix = primary { "(" [ arg { "," arg } [ "," ] ] ")" | "[" subscript "]" | ( "." | "?." ) NAME }
arg = expr | WORD ":" expr | "..." expr ;  subscript = expr | [ expr ] ":" [ expr ]
entry = ( WORD | STRING | "[" expr "]" ) ":" expr   (* a dict's, and a `lang` statement's *)
```
- A block outside statement position is a whole `expr` and must be an action block; an operator on it needs parentheses.
- `lambda` is a primary. A `(` holds parameters only when `=>` follows its `)` (`after_parens`; looked for only when a `)`, `...`, `*`, `**`, or a name and then `,` `)` or `=`, follows the `(`). A body whose first statement starts `NAME:`, `STRING:` or `KEYWORD:` is `` a `{` after `=>` starts a function body, not a dict `` (hint `=> ({a: 1})`). An anonymous `func(` is `an anonymous function is written (x) => ... now`. The tree is a `FuncDecl` with no name.
- `lang` is a name, not a keyword: a statement is `lang` only when it starts with the names `lang` and NAME and a `{` follows (`Parser::lang_stmt`); `let lang = 1`, `f(lang)`, `e.lang` are names. Its entries are a dict's (`dict_entries`), their keys checked (17.2). The tree is `StmtKind::Lang { name, entries }` (17.2).
- `import` then a string is a V2 module (`StmtKind::Import`, 6.4), unless a `from` follows in the statement; then `{`, a name, `@TAG` or `*`, an import from blocks or packages (`StmtKind::EngineImport`, `Parser::engine_import`). One name needs no braces (`import f from m`, `import "$x" as dx from m`: `imports_one` looks for the `from`); the tree is the one of `{ f }`. Then anything else, `expected a path string after import`. `@import` in V2 code is `in V2 code, @import is written import now`, with the statement rewritten as its hint when it is on one line (`rewritten_import`). Other languages' forms get V2's in their hints: `import numpy as np` (the label `numpy`, then `as`) names `import py.numpy as np`, JavaScript's `from "x"` names `js.x`, a `.v2` path after `from` names `import "./x.v2" as x`.
- A `catch`'s name can't be one of V2's error types (`ERROR_TYPES`: DOCS 3.9 and 10): ``expected a name for the error, found the error type `ValueError` ``.
- A `{` after an operator starts a dict (3.3). Where it is the body's of an `if`, `elif`, `while` or `for` whose last value is missing, the error is at it, not in the body: ``expected a value after `>=`, found `{` `` (`value_missing`).
- Assignment is a statement. Limits: 256 nested levels (`nested too deeply`), operator chains 10,000 deep (`expression too long`).
### 4.2 Precedence
DOCS 3.4's table.
### 4.3 AST
`EngineBlock`: `UnitId` (file + byte offset of the `@`), tag, label, args, processed `body`, `UnitLoc`, `exports` (present: a definition block), inner `@import`s. `Selector` keeps text as written. `Extern` holds the `Sig`s parsed at parse time, or its preprocessor lines and no `Sig` (3.9).
### 4.4 Block bodies: lines, directives, dedent
`syntax/directives.rs`:
1. **Lines**: a one-line body is trimmed, never dedented; multi-line bodies drop the header and closing lines.
2. **Directives**: a line whose first token is `@export` or `@import` is V2's, whatever the foreign string state; `@@` escapes it. Its lines are blanked. `@export { * | NAME | KEYWORD | STRING, … }`, or one of them without braces; `@import` likewise, with `as NAME` and `from SEL` and without `*`. One after code on its line is an error where the text is surely code (`stray_directive`). Several `@export`s merge; compiled blocks export bare function names.
3. **Dedent**: m = the fewest leading spaces and tabs over code lines with text that isn't only a comment (Plain knows no comments); their first m chars must match (`block indentation mixes tabs and spaces`). m chars come off every line that starts with them; the rest go in `UnitLoc.kept`. The body ends with `\n`.
### 4.5 Static checks
Lexing and parsing stop at the first error. A parsed file gets every check of `syntax/check`, reported in source order, as `v2 check` does: labels, placement, imports, redeclarations, loops, unused values (a lone name that nothing declares gets the keyword it is near, or V2's way for `pass` and `raise`: `other_word`). A compiled block's rules are parse errors (args in `Parser`, the rest in `directives.rs` `compiled_directives`).

---

## 5. Host runtime
A tree walker over the AST plus 5.12's register code, on the interpreter thread only.
### 5.1 Values
`Value`: `Null`, `Bool`, `Int(i64)`, `Float(f64)`, `Str`, `Bytes(Rc<[u8]>)`, `List`, `Dict`, `Func`, `Handle(Rc<HandleRef>)`, `Error(Rc<ErrorValue>)`. `Callable`: `Closure { decl, env, name }`, `Builtin`, `Proxy { session, unit, name }` (13.4), `Route` (11.8), `Waiting` (12.7), `Native` (16.1, 15.8), `Carried` (a function of the compiled program, in a built program's runtime: 23.6). `ErrorValue`: `kind`, `message`, `data`, `lang`, `foreign_type`, `cause`, `trace` (a `Trace`, 5.9), and the `OnceCell`s `span`, `hint`, `detail`.
- Clone is O(1): lists and dicts are shared, the rest immutable; `.copy()` is shallow.
- `Str` is an `Rc<str>` until `+=` grows it (`Str::append`) into an `Rc<Grown>`, appended in place while `Rc::get_mut` allows (no other holder, no 5.4 `Weak`). One of 16 KB or more made in a buffer (what `read_file` and `exec` read, a `replace`) is a `Grown` from the start: a copy would take its time, and the memory twice (`From<String>`; v2rt's `v2_buf_take`, `v2_buf_bytes`). Its buffer is cut to it.
- `DictMap`: insertion-ordered slots (`None` = removed, nothing shifts) plus a hash index past 8 slots (seeded at start, so keys from outside can't be chosen to collide); compacted when slots exceed twice the entries plus 8. A new key takes the first place its search met whose key was removed, or one put in and removed over and over would leave a row of them to pass.
- **Frame cycles** (`env.rs` `Gc`). Leaving a frame with closures made at or below it walks what its slots reach; what has more holders than the walk found is held from outside and lives; unreached frames are cleared. A frame whose values lead nowhere isn't checked again when a closure over it is let go of (`leaf`): a cycle through it goes on through its parent, which is. For the same reason the frame of a scope whose functions use none of its names (`Names::hollow`) is never remembered, and a walk sees no values in it and doesn't count it. A missed reference may keep memory, never free what is in use. A walk notes 40 bytes about each value it goes over, and nothing about a list or dict that one value holds and that leads nowhere: it counts with its holder (`each_plain`). Frames still held when left are remembered; a collection walks them all at a scope exit once the program has made as many list items, dict entries and frame slots as the last one found alive (at least 100,000). Strings and bytes (one for each 16 bytes) and handles (1,000 each) that a remembered frame reaches count too, once until the next collection (`weight`). Container-only cycles and cycles through another language are never collected.
- Freeing is iterative (drops queue their contents), so deep nesting can't overflow the stack.
- **Small blocks** (`alloc.rs`, the program's allocator): memory of up to 128 bytes comes from lists of freed blocks, one for each 16 bytes of size, cut from chunks of 64 KB. A freed block serves its own size only, so each time the chunks have doubled, from 8 MB on, those that are free again go back to malloc, and the free blocks of the others into the lists in the order they lie in: in any other order each is a cache miss (`give_back`; in v2rt too). Of the free ones the last in each 64 MB stays (malloc's heap for a thread is made of pieces of that size): malloc would give the end of its heap to the kernel, for page faults when a loop's next values need it. A copy made by `parallel()` counts from the chunks it was given, as such a look writes to each page it shares with the program. A new chunk is what malloc has for 64 KB, if one of three asks gives a multiple of 64 KB: asked for such a place, malloc looks for twice as much, so the hole that one chunk left would never serve again. Where none does, it is asked for such a place, and first taught to take more than 128 KB from its heap: it would map each by itself, and give it back to the kernel. (The empty block that teaches it is a page longer than what it looks for then: a hole that serves the lesson, which teaches nothing, serves the chunk too.) (An older glibc, as Ubuntu 22.04's, sets up to 1 KB behind that place apart: it is let go of, or the next chunk wouldn't lie right behind, and three such gaps are what malloc has first from then on.) The interpreter thread and main, which reads the config, have lists of their own, and get 32 new blocks of a size at a time; the other threads share some under a lock, which `fork` holds; full lists go round between them. Bigger blocks are malloc's.
- **Big blocks**: malloc maps one of 128 KB or more by itself, with a page fault for every 4 KB, and gives the free end of its heap back to the kernel, until a mapped block as big is let go of whole. A text cut to its length never is, and of values made anew a little longer each time none fits the next. So for each mapped one (glibc marks it in the word before it) of up to 32 MB that a value is made in, or cut to, an empty one of four times its size is let go of (`big`; in v2rt too), and one of 2 MB once 4 MB of malloc's blocks were let go of (`gone`), for smaller ones made anew (again after 4 MB more, if malloc had a hole for that one: it learns from mapped ones alone). Not where a value grows: a mapped block grows without a copy, one in malloc's heap is there twice while it is copied. So one that grows past twice the biggest that was let go of is mapped by itself, though malloc was taught to take that size from its heap (`larger`; v2rt's `v2_realloc`).
- Blocks and `import`s from blocks and packages in a function resolve against its declaring file.
### 5.2 Equality, ordering, truthiness
- `eq`: IEEE floats; `Int` vs `Float` exact (`f.fract() == 0.0 && -2^63 <= f < 2^63 && f as i64 == i`, never `i as f64 == f`); lists and dicts pairwise (dict order ignored); handles by session and id; functions and errors by identity (`Proxy`: session, unit, name; `Route`: its route; `Native`: its address); different types `false`, never an error.
- `eq` and `str()` past 1,000 levels: `RecursionError: value nested too deeply (or cyclic)`.
- Ordering: number–number (exact, NaN `false`) and str–str (code points) only. `sort` puts NaN after every number. Every handle is truthy.
### 5.3 Operators
- Ints use `checked_*` (`ValueError: integer overflow in '*'`). `%` floors, also on f64. A zero divisor: `ValueError: division by zero`.
- Repetition uses `checked_mul` and `try_reserve_exact`; over 1 GiB of text or 100,000,000 items is `ValueError: repetition result too large: …`.
- A `null` operand's TypeError says where the null came from (`interp.rs` `null_hint`; for a variable, only what every value it can have says: `syntax/setters`, made from the file's text when a hint first needs it, which keeps that for each variable; before its `let` a name is the variable outside, and in a function made there it can be both), also for `op=` and a unary minus (their hints are in the operator's `Site` in a built program: `Gen::null_site`), what a `for` goes over (`loop_null_hint`) and what `[ ]` reads (`index_null_hint`); a float where an int belongs (the index of a list, str or `bytes`, a slice's or a range's bound, an int argument of a builtin or method but `div`'s and a `step`) names `div(a, b)` (`error::whole`, v2rt `v2_whole`).
- `x op= y` evaluates the target's container and key once; `s += t` appends in place (`env::grow`) only while the target still holds the string read. An operator on a handle: 11.7.
### 5.4 Strings and bytes
Positions are code points. `Interp` keeps an 8-slot round-robin `CharIndex` cache (a `WeakStr`, byte offsets every 64 chars) matched by `Str::addr`; the `Weak` pins the address and blocks in-place growth. A string `+=` grew (`Grown`) keeps its count of chars as it grows, so `len()` of it, and positions in one that is all ASCII, use no entry, and a loop that tests the length of a growing string stays linear; v2rt counts one the first time it is asked to (`Str.chars`), which then stays counted through appends the same way (a piece longer than the text drops the count: a text put together from pieces may never be asked), and it keeps such offsets for 8 strings too (`mark` in `value.c`), which growing leaves right. `${x:.Nf}`: an int prints exactly, a float rounds its exact binary value. `decode`/`encode` are strict UTF-8.
### 5.5 Members, indexing and optional chains
- `d.name(args)` calls the key only when it holds a `Func` or callable handle (`HandleRef.callable`), so module namespaces and `extern … as ns` dicts act as objects and JSON data keeps the dict methods.
- Handles: `op getattr`, `call`, `op getitem`, `op setattr`, `op setitem` (11.3).
- `OptChain`: a `null` receiver of `?.` ends the whole chain with `null` before any later step or argument runs (`Interp::chain` gives `Ok(None)`). Parentheses end a chain.
### 5.6 Environments and declarations
`Env = Rc<Frame>`: a layout, `slots` (`Option<Slot { value, is_const }>`), `parent`, `closures`, collector fields.
- `syntax/resolve` gives each scope a layout (parameters, rest, loop variables, catch name, hoisted `func`s, then statements) and each use a position. An empty slot = not declared yet: access walks `parent` by name. A `RefCell` borrow lasts one slot access.
- Each `if` arm, `try` part and loop iteration gets a frame; a body that declares nothing and makes no function gets none, except a `catch`'s. `Body.reusable` loops share one frame (`env::shared_frame`, `env::end_iteration`) with the same pacing; `for` keeps its own copies of non-scalar loop variables (`item_iteration`). Unheld frames go to `env::POOL` (256).
- `const` names, the names an `import` from blocks or packages binds, and `extern` names are const. `NameError`: `'x' is not declared`, `'total' is used before its let on line 12` (`FileScope.top`), `'summe' is not declared here: …` (`FileScope.inner`).
- `func`s hoist on body entry. When a scope ends, a frame a closure holds keeps only the slots inner functions use (`Names.kept`, `env::trim`); a function holding a block keeps all (`keep_reach`).
### 5.7 Calls
Callee first (`r.name(args)` resolves the method first), then arguments left to right. One binder for `Closure` and `Builtin`:
1. Positional args fill parameters, extras the rest: `ArityError: greet() takes 2 positional arguments but 3 were given`.
2. Named: `got an unexpected argument 'x'`, `got multiple values for argument 'x'`, `cannot take rest parameter 'x' by name`.
3. `missing required argument 'name'` (all listed), before any default runs.
4. Check the depth and the stack, push the `CallRecord`, make the frame, bind or evaluate defaults in it.
5. Hoist and run; no `return` gives `null`.

`direct_call`, `call_value` and `call::bind_plain` are fast paths that must bind, fail and release exactly as the binder. Named args to a session without the `kwargs` cap, or to `Native`: ArityError before sending. Foreign callbacks use the same binder, only while V2 waits on that engine (9.7).
### 5.8 Control flow and frame discipline
`Exec<T> = Result<T, Flow>`, `Flow { Error, Return, Break, Continue, Exit(i32) }`. `exec(stmt, env)` and `eval(e, env)` take the `Env` as an argument, never interpreter state, so a `catch` sees its own function's locals.
- `calls: Vec<CallRecord>` and the VM's activations hold the active calls. A record is pushed, the call run with its result in a local, then popped: never a `?` between.
- `finally` runs for every flow but `Exit`; if it completes the pending outcome goes on, else its flow replaces it. `Exit` skips every `finally` and unwinds foreign and native frames. Interrupts never become a `Flow` (6.5).
- Iterables are evaluated once: lists and dicts are snapshotted; `a..b` and the builtin `range(…)` are lazy counters. `for … in x.lines()` with x a string takes line after line from it and makes no list (`interp::lines_of`, `Op::IterLines`; v2rt's `v2_next_line`); only the walker makes one.
### 5.9 Errors, traces and limits
- Fields and kinds: DOCS 3.9 and 10. Every kind can be caught.
- The first raise sets span and trace; `error()` sets neither. Trace: the raise span, then each active call's name and call site (activations placed by the records below them). A raise keeps names, files and lines; the text is made when first read (`Trace`), as most caught errors' never is. A proxy call adds the reply's mapped frames (12.6).
- Past `recursion_limit` active calls (18.2; an import's top level is one): `RecursionError: maximum call depth (10000) exceeded`. A stack guard compares a local's address (`black_box`) with the thread start's and raises past 7/8 of the stack: `RecursionError: maximum call depth exceeded at N calls deep: a memory limit for this shell (ulimit -v) left V2 a smaller stack`, or `V2's stack of 4096 MB is full` where no such limit did (1.3). The hint of all three is to end the recursion or use a loop; only the first's goes on to `recursion_limit`, and not at its maximum (`TOO_DEEP`, in v2rt's `call.c` too). Cross-language nesting: 64 (9.7).
- Did-you-mean: OSA distance on lowercased names, `d <= 1` up to 5 chars, else `d <= min(3, (len + 2) / 3)`, for a keyword at most 2 (`near_keyword`); an accent-folded match (`error::folded`) counts 0. `osa` computes only the band within the limit of the diagonal (three rows), so a long missed key costs its length. Candidates: names declared so far (innermost first), later top-level names, builtins; last, but not for an assignment's target, `true`, `false`, `null` or `return` with two neighbouring letters swapped (`swapped_word`). Habits come first (`interp.rs` `name_habit`, the builtins' old names too; `habit` for methods and fields, the same table as v2rt's `v2_habit`; `imports.rs` `import_hint`).
### 5.10 Builtins
DOCS 3.11 is the behavior. Builtins live in the builtins frame, so user names shadow them.
- `input(echo: false)` on a terminal clears `ECHO` (`builtins::EchoOff`); Ctrl+C (`restore_terminal`) and Ctrl+Z (`echo_around_stop`) restore it, and so does a prompt whose write fails before the error ends the run (v2rt: `broken_pipe` calls `v2_echo_back`). 1000 `null`s in a row raise an IOError.
- Standard input has one reader (`runtime/stdin.rs`; v2rt `io.c`): `input`, `/dev/stdin` and blocks (9.9) take what comes next from its buffer, and what blocks give back goes in front. Before a worker or a program may read fd 0 itself, V2 sets a file's position back to where it has given it out to (`settle`, before each frame to a worker), unless the file has something else there, as a program that a block started has moved the position (`seek_back`), and keeps what it holds: before it uses that again it seeks forward, and drops it if the position shows that somebody has read the descriptor (`resume`). A copy of `parallel`, which shares the position, forgets it without a seek (`forget`). After some came back a block gets 4 KB next, then twice as much each time, so that a line each in turns doesn't move 64 KB each time.
- `read_file` and `exec` read at most 1 GiB (`process::read_capped`), and what doesn't say its size with room for 64 KB in each read: of a packet the rest would be lost. The text of `read_file` and `input` is strict UTF-8 (`not_utf8_kind`, `cut_utf8`); `exec`'s is lenient (`child_text`).
- File builtins refuse a path that starts with `~`, `~user` or a shell variable (`config::unexpanded`), and `read_file`, `write_file` and `remove_file` a `/` after a file name (`module::trim_separators`), before the OS sees it; an error on a path through a broken link says so (`module::link_error`). `/dev/stdout` writes via `Out`, `/dev/stderr` to stderr once `Out` is flushed (`to_stderr`); `/dev/stdin` reads V2's stdin (`read_path`).
- `exec` runs `argv` without a shell (`process::run_captured_as`), adding `PYTHONIOENCODING=utf-8` when unset; the child tree is killed on return. An `IOError` for a program that can't start says what to do where V2 knows: a name that a shell would have expanded (`shorthand`, `unexpanded_hint`), one that holds a whole command line (`words_hint`), a file whose `#!` line names no program (`lost_interpreter`), one without its x bit (`unmarked_hint`). Code in a message has `\${` for a text's `${` (`quoted_text`, v2rt `v2_quoted`).
- `float(s)` and float literals read through `lexer::parse_float`: Rust's parser stops reading an exponent at 655,360, so a number whose exponent is that big is folded first (`lexer::folded`), and reads as v2rt's `strtod` reads it.
- **`Out`** (its own 64 KiB buffer, written to fd 1 and not through std's stdout, which keeps an unfinished line) is stdout's only writer. It flushes every write to a terminal; else at 64 KiB, after 100 ms (`flusher`, under the same lock), and before native calls, worker frames, spawns, `sleep`, `input` and stderr writes. A closed pipe stops the run (6.5).
### 5.11 Methods
Messages name the type (`list.get()`). Where what `map`, `filter` or `sort` is given can't be called with one item, the error says what the method passes (`callback_error`); a handle's and another language's function's errors stay their own. `sort`'s comparator is total and runs no user code. It sorts numbers that go in the keys' order (`by_rank`; v2rt's `sort_ranked`), by their bytes when there are many, then compares the keys of those that are the same: a string's is the eight bytes after what all the strings begin with, and more than 16 with the same ones are sorted so once more among themselves, twice at most (`texts_in_order`, `sort_texts`). Up to 11 strings are only merged. Where they only go up, or only down, for the first half or more (a sorted list that got some more), the rest is sorted by itself and merged into them (`nearly_in_order`). A run only merges those of at most 12 kinds too, as 32 from all over the list tell, none of 256 bytes or more (`of_few_kinds`; by a key not before the second look), and without a key 256 and more in a few sorted parts, eight at most, that take no more steps to merge than three equal ones (`of_few_parts`; so names in the order they are counted in). **Borrow rule:** no `RefCell` borrow of a list, dict or frame is held across user code or a session round trip; `map`, `filter`, `join` (unless all are strings), keyed `sort` and `str()` clone elements out first.

---

### 5.12 Compiled code
A function body compiles at its first call (`interp/compile`, `interp/vm`). The walker stays the definition: output, errors, evaluation order, **release order**, and 5.1's frame counting.
- **Eligible**: no engine block, `import` (of a V2 module, a block or a package), `extern` or `lang` statement, and no function that uses (itself, or in one it makes) a name of a nested scope it is made in. A function that uses no name of the scopes it is made in needs none of their frames: each has a stand-in, empty and counted nowhere, between the function and the frame further out (`Interp::stand_ins`), so names are as many frames away as the resolver says. Bodies that make functions that use names of their own scope, or have a default that makes a function or holds a block, run as **framed code** in a call frame of their own, as the walker's: the names inner functions use (`Names.kept`) stay in the frame; the others are in registers while it runs, where a collection finds them too (`Frame.window`), and back in the frame when it is left, for the release order. `Err(Ineligible)`, `Err(Unsupported)`, a body too deep at the stack guard, or one over 65,536 ops stays walked. Debug `V2_TEST_NO_VM` compiles nothing.
- **Loop regions** (`Body.region`): a walker loop needing no heap frame compiles once, by the same rule for the functions made in it.
- **Registers** live in one `Vm.regs`; every op indexes it afresh, so no reference outlives an op. Locals are cloned where the walker clones; temporaries are moved. Scopes count as made frames (`env::made`, `env::leave_registers`).
- **Unwinding**: each op that can fail has a plan (`Undo`, latest first) releasing temporaries, calls in progress, scopes, iterators and `try` state in the walker's order.
- **Calls**: a compiled closure given exactly its positional arguments runs in the same dispatch loop (a window above the caller's, an activation) and uses no native stack, so the guard counts each as `VM_FRAME` bytes. One given fewer, or some by name, the rest defaulting to literals (`Code.defaults`, negative numbers too): each argument goes to its parameter's place in the window and the defaults to the others (`filled`); so does one of up to 8 arguments to a function with a rest parameter, whose list is made of the arguments past the others' and counted before the frame, as the binder does (`put_args`). `Prep` pushes nothing for it, and its frame counts at its `Call`, where the walker makes it. It runs in the loop too (`enter_filled`); one by name that the VM calls, or one too deep, runs apart (`call_filled`). `o.f(…)` where no type has a method `f` calls a dict's compiled closure given exactly its positional arguments the same way (`CallField`), the dict held in its register until the call ends. A call of framed code without a rest parameter, given exactly its positional arguments, runs in the loop too (`enter_framed`), its frame made by `Prep` and left when the call ends, by its result or an error (`end_framed`); from the walker it runs through `run_framed_body`. Other calls take the walker's paths.
- **Dict literals**: one of up to 8 constant keys, all different, is made by one op when its values are there (`MakeDictK`, `Code.shapes`); any other a key at a time.
- **Conditions** (`Compiler::branch`): `&&`, `||` and `!` of comparisons, bools and locals jump where they are decided, and `x == null` is a test of the tag (`JumpNull`: only null equals null). Another first operand is kept until the second is done, as the walker keeps it.
### 5.13 Machine code
On Linux x86_64 compiled code runs as copy-and-patch machine code (`runtime/jit`, `interp/machine.rs`); the VM's ops stay the definition.
- Stencils are C functions in `runtime/jit/stencils.c`; `gen.py` cuts them into `stencils.rs`, checked in with the C file's hash (a unit test fails when stale), so building V2 needs no clang.
- Every code gets machine code. A run that comes from Rust (a walker's call, a callback) enters it only when the code loops or calls a function with positional arguments (`Machine::entered`), as entering costs more than short code saves; `run_each` (below) and debug `V2_TEST_JIT_ALL` always enter it. Each op has a stencil or `op_vm`, a call to the op's own helper (`helpers!`: the VM's code for it, the one text `op_arms!`). A stencil does ints, floats, list items by an int, dict values by a field or a string, `op=` on numbers in all of these, outer names, characters of ASCII text, comparisons of strings, `s += piece` where `s` has room (5.3; short ASCII pieces), `xs.push(x)`, `d.get(k)`, a `for`'s next item of a list or dict (`vm.rs` `Items`: the snapshot's next value and its end, which both read), copies, calls of compiled functions and their returns, `div`, `min`, `max` and `abs` of ints, and leaves the rest to its slow path. A value let go of is one less on its count there; Rust frees it when it was the last, in the order the VM does. Only the stencils for numbers use the float registers. Pages are writable, then executable, never both.
- Ops that often come together run as one step (`fused`): an item of a local's list or string by a local index (plus a constant), an item of a local's list by a constant one, an item of that item, a field, `len` of a local's list, an item of a local's list set to a local or a constant, and in a range's loop everything from a round's end to the next one's start. The step stands in its first op's place and jumps past the last. Where it can't be done, that op's own code runs instead and the ops after it, which are all still there.
- A code gives up its machine code when it fell back to the VM's loop more than 64 times and more than once in four runs (`Machine::stepped`; an op after the last loop doesn't count); a builtin's call is not a fall back.
- `map`, `filter` and a sort's keys call a compiled function of one parameter with one state for all the items (`run_each`): one call record and window, and for each item its own count (5.1), variables let go of and machine code run.
- A builtin called with positional arguments is one op (`CallBuiltin`), the commonest done in place (`quick_builtin`).
- **Never add anything to `vm_loop` for machine code**: one more value held through it costs every op.
- A field (`d.k`) is looked for where its name was last found (`Name::method` remembers the slot): there when the entry's key is the name's own string, which it is for every name and every key of a dict literal (`lexer::intern`), not for a key put in with `d["k"] = v`.
- A call site remembers the function it last called by its declaration, so every function one `func` makes is the same to it; the variables it was made over are read from the function each time. For a call that names arguments or leaves some out it remembers each argument's parameter too, and where the defaults are. What a site remembers goes stale when a function's code is freed or gives its machine code up.
- A call of the function its site remembers is done in place within 5.9's limits and while the registers have room for its window, and a return while the collector has nothing to do (`Gc::at`) and every variable let go of is a plain value or one less on a count. The return pops the activation, whose room was made before machine code began, and goes on at the call's second stencil (`op_called`): it lets go of the function called and puts the result where the call wants it. The stencils read the VM's own words for this (`vm.rs` `words`); a callee's window starts where its caller's registers end.
- A method call keeps the method it found on `Vm.methods` while its arguments run, except where looking again finds the same one (`methods::no_target`): on a str, bytes or list, and on a dict that never had a key of a method's name (`DictMap::may_name`) when no argument runs code.
- A character of a text under 64 bytes is taken once its words are seen to be ASCII; a longer text must be one of the two `CharCache` last found to be ASCII and still holds (its entry's `Weak` keeps the address from being used again).
- `Value` is `repr(u64)` and `.cargo/config.toml` has values copied in words: the CPU makes a load wait when it spans bytes just stored in smaller parts. Write a value where it is to stay; don't build it and copy it.
- The stencils have the tags of `Value` and of an empty register in them as numbers. `jit::layout` checks those and `Value`'s layout at start, and leaves machine code off if any differs. Each call counts `VM_FRAME`. Debug `V2_TEST_NO_JIT` turns it off.
### 5.15 `parallel`
`parallel(items, f, workers: null)` (`runtime/parallel.rs`; `v2rt/parallel.c` step for step) runs `f` over a list snapshot in `fork`ed copies and gives what a loop would: results, output in item order, the first failure in item order.
- Before forking, output is flushed and the locks a helper thread could hold are taken (stderr's, and `fork_lock` in `process`, `builtins` and `build/carried`). The watchdog tracks copies (`copy_started`, `copy_reaped`) so Ctrl+Z stops them too.
- A copy: `PR_SET_PDEATHSIG` SIGTERM, stdin `/dev/null`, output to memfds; it can't run blocks, reach workers or call `@go` functions, whose threads aren't copied (`in_copy()`); it ends with `_exit(0)`. Only data comes back. It loads a compiled block that waits (12.7) as the run does; of those that build one, the first holds a lock on the file `turn-KEY` in the run's folder, and the others wait for it and then go on together (a build that failed isn't repeated one after another).
- An item's word is a frame with its result and what stdout's and stderr's files hold past the last item's end (`Own.sent`), which are then freed there (`sys::free_start`), never emptied: a thread or a child of the native code's may be writing.
- Native code that crashes, or a Zig panic, in a copy: the report's error is the item's (`died`), sent with what the item printed, and the copy ends with `_exit(0)`, without a core file. Where the report can't be made (16.7), its line is (`crashed`, without the heap): a ForeignError at the call of `parallel`. A copy that ends without a word is an Error, and so is a host panic in one, whose memory native code may have written over.
- The first failing item stops the rest (SIGTERM, SIGKILL after 500 ms).

---

## 6. Program execution and modules

### 6.1 Startup and the run

1. Parse argv (19.1) and load the config (ch. 18). A usage or config error, or an unreadable script, exits 2.
2. Parse and check the entry file and, transitively, every `import "…"` file, once each (ch. 3, 4). An entry-file `SyntaxError` prints `file:line:col: SyntaxError: msg` (2.4) and exits 1 before anything runs; an imported file's diagnostics wait for its `import`. `v2 check` stops here.
3. A script whose built program is in the cache runs as that program (23.5). Else build the entry `FileScope`, hoist top-level `func`s, run, end (6.5).

### 6.2 FileScope

One per file (`engines/imports.rs`), kept for the run: module frame, definition blocks in source order, block bodies, names, the sets of 12.7, 13.3 and 13.4, module aliases. Blocks, labels and selectors are file-scoped.

### 6.3 Blocks as statements and expressions

Action blocks are expressions; as statements the value is discarded (`want_value: false`: awaited, never encoded). Definition blocks are statements (4.5). The value of a compiled or `run` program is its stdout (17.3).

### 6.4 V2 modules

`import "PATH" as name` declares `name` in the current frame.
1. PATH resolves against the importing file's folder, then `fs::canonicalize`. `runtime/module.rs` `locate` refuses missing files (`ImportError: cannot find module './util.v2' (looked for /p/util.v2)`), broken links, pipes, folders and other extensions, for the startup parse, `v2 check` and the import alike, so none is read. A case-only mismatch is a missing file whose message names the right one (`did you mean './Util.v2'?`); in a folder that ignores case it works. A package's name in PATH's place (`import "lodash" as x`) gets how a package is imported (`package_hint`).
2. `Interp.modules` is keyed by canonical path or file identity (`SourceMap::same_file`). `Done(ns)` binds; `Failed(e)` rethrows (a top level never runs twice); `Running` is `ImportError: circular import: a.v2 -> b.v2 -> a.v2`; stored diagnostics fail with `ImportError: cannot import './util.v2': util.v2:3:9: SyntaxError: <message>` (`data`: all of them). Else check depth (5.9), push `import_stack` and a `CallRecord`, mark `Running`, run.
3. The namespace is a new dict of the module's bindings minus `_` names: shared, a snapshot. A failure is stored and propagates. Modules share the entry's project root and config.

### 6.5 Ending the run: exit codes and shutdown

Exit codes: 19.1. A normal end, an uncaught error and `exit(code)` share one path: flush, print the error, shut sessions down (8.7), kill remaining child trees, flush again, print 8.7's notes; main removes the run dir.
- **Ctrl+Z:** the watchdog (`process::suspend`) stops each child's group, passes the signal on to `parallel()`'s copies (each stops what it started, then itself) and stops v2, and continues them after. v2 stops by SIGTSTP's default action (`stop_here`): where no shell could continue it (an orphaned process group, as in `ssh -t HOST v2 a.v2`) the kernel ignores that, and v2 goes on, as any program does there; when its group leads the session it doesn't stop its children either (`in_leading_group`), as readline would forget its question at their SIGCONT. A copy that stops only after v2 went on is continued while v2 waits for the copies or ends them (`wake_copies`). What another V2 that a block or `exec` started runs itself isn't stopped: those have sessions of their own. In v2rt the handler does it (`on_tstp`).
- **Interrupts** (SIGINT, SIGTERM, SIGHUP, SIGQUIT, unless ignored at start): the handler (`sys::note_signal`) only sets `INTERRUPTED` and keeps the first signal (`SIGNALED`); only the interpreter thread has them unblocked (main blocks them as it starts the first thread: until then, the config's reading included, they end v2). The watchdog kills every child tree, writes `Out` (≤ 300 ms), restores the terminal, removes `<run>`, then ends v2 by the same signal (`die_by_signal`), or, as the first process of a container, which no default action ends, with `_exit(130)` (v2rt's `stop` too): no `bye`, `catch` or `finally`. The terminal's settings are those of v2's start; in the terminal's background they were the shell's line editor's, so then those as v2 first starts a worker or a program, or a block asks for input, in the foreground (`remember_terminal`). The interpreter thread then prints, spawns and catches nothing (`process::stop_if_interrupted`), and `input` and `read_file` give nothing: a pipe that closes then is a writer that the same Ctrl+C stopped, not the input's end. For a program or a worker that reads the pipe itself it kills the one it waits for as soon as the signal ends its wait, not at the watchdog's tick (`kill_if_interrupted`).
- **Closed pipe:** `BrokenPipe` on stdout or stderr stops the run quietly with exit 141 (`process::exit_broken_pipe`), the terminal's settings put back if a block that waits for input changed them or has raw mode on (9.9). Other failed output writes are `IOError`s; a failed final flush prints `v2: cannot write to stdout: <os message>` and exit 0 becomes 1.
- **Panic:** `v2: internal error: <message>`, exit 101.

---

## 7. Engine registry and resolution

`engines/spec.rs`, `registry.rs`, `resolve.rs`.

### 7.1 Data model

An `EngineSpec` (`kind` `Bridged | Compiled | Run`; `session_of` `js` for ts) resolves to a `ResolvedEngine` (`origin` `Path | Venv | Config`, absolute `argv`, `version`, `skipped`). The `Registry` has the built-in engines and `v2.toml`'s; a `lang` statement adds one while the program runs (`declare`, 17.2). Resolution is lazy and memoized per id, failures included.

### 7.2 Built-in engines

`spec::builtins`: py (`python3`, `python`; ≥ 3.10), js (`node`; ≥ 22.13, not 23.0 or 23.1), ts (js's session), c and cpp (`cc`/`c++`, `gcc`/`g++`, `clang`/`clang++`; gcc ≥ 7, clang ≥ 5), rust (≥ 1.56), zig (≥ 0.14), go (≥ 1.21), lua (`lua5.5`, `lua5.4`, `lua`; ≥ 5.4), and the run engines ruby, java (≥ 11) and cs (`dotnet run`; ≥ 10). Shells aren't built in.

### 7.3 Tags, UnknownLangError and `has_lang`

`canonical_tag` (`scan::ALIASES`) maps aliases everywhere. `resolve_tag` raises `UnknownLangError: unknown language '@pyhton' (did you mean '@py'?)`, or `… — known languages: …; declare it in [lang.perl] in v2.toml, or with a lang statement` (shell tags: `registry::shell_engine`, whose hint is `lang sh { run: "bash {file}", ext: "sh" }`). `has_lang(name)` (`Registry::engine_available`) is `false` for an unknown tag, else whether resolution succeeds; it never starts a session.

### 7.4 Custom engines in the registry

A custom engine resolves by finding `command[0]` only: `LangNotFoundError: 'perl' not found on PATH (language declared in /p/v2.toml)`. A path that is there but can't be run says why (`registry::unusable`; doctor: `broken`): `'/p/tool.sh' isn't marked as a program (…); mark it once with chmod +x /p/tool.sh` for a `#!` script or an ELF file, `… and has no #! line (…); run it through its program: PROGRAM /p/tool.py …` for any other, `is a folder, not a program`, `can't be run: <OS message>`.

### 7.5 Finding an executable

`first_program`: a name with `/` joins its base (18.1), a `\` being part of a name as in every path; else absolute `PATH` entries passing `X_OK`, never the cwd or relative entries (`~` ones: `tilde_skips`). Hits are regular files, spawned by absolute path.

### 7.6 Per-engine rules

- A configured command or venv (18.3) never falls back: `LangNotFoundError: language 'py' program '…' not found (set by /p/v2.toml)` or `… is not usable: <reason>`. Too old is worded as in 7.8; where neither the file's name nor its output names the language (`EngineSpec::names_itself`; the probes of c, cpp, zig, go, lua, java and cs read any program's version), `… is too old, or isn't C: found 3.14.10, V2 needs 7.0+ (it printed: Python 3.14.10)`.
- Else the candidates, folder by folder, stop at the first usable hit; others go to `skipped` with a reason (`too old: 3.9.6 < 3.10`, `version probe timed out (10 s)`).
- py uses a venv's `bin/python` or `bin/python3` only with `pyvenv.cfg`; broken venvs have their own messages (`venv_maker`, `foreign_venv`, `activated_venv_problem`).
- ts resolves as js. rust's `host` must be V2's triple; builds use the `<sysroot>/bin/rustc` rustup picks. go builds with `GOTOOLCHAIN=local`.

### 7.7 Version probes and the probe cache

A probe runs `argv + probe args` (stdin null, the user's cwd, 8.3's rules) for 10 s; a configured program's or venv's for `startup_timeout` if that is longer (30 s by default; 0 = no limit). Only usable results are cached, in `~/.v2/cache/toolchains.json` (`{"format": 1, "entries"}`), keyed by sha256 of argv, path, size, mtime, V2's version and the engine's spec (for a venv's python also its `pyvenv.cfg` and the Python that names); rustup's proxy, which picks a toolchain by folder, is never cached; doctor re-probes.

### 7.8 LangNotFoundError messages

`LangNotFoundError` (exit 3), from `resolve::not_found_message`: a head (`language 'py' (Python) not found`, `… is too old: found 3.9.6, V2 needs 3.10+`, `… was found but doesn't run (see why below)`), then `tried:`, `skipped:`, `fix:` (`library_fix`, `limit_fix`, `probe_fix`), `install:` (`spec::install_hint`: apt or dnf per `/etc/os-release`; none for run engines) and `or set [lang.py] program in v2.toml, or V2_LANG_PY`.

---

## 8. Sessions and worker lifecycle

`engines/session.rs`, `process.rs`. A session is a bridged engine's one worker (js's also runs ts), from first need (12.7) to the end of the run.

### 8.1 Session

`Session` (`Interp.sessions`, indexed by `SessionId`, never removed): state, child, protocol reader (`process::UntilExit`) and writer, `hello` and caps, the pending stack (innermost last), release queue, callable table, timeouts, sent errors (9.6). `State`: `Handshaking | Ready | Closing | Closed | Dead(reason)`; reasons `SpawnFailed`, `StartupTimeout`, `CallTimeout`, `Protocol`, `Exited`.

### 8.2 State machine

First need spawns; the `init` reply makes it Ready; requests nest on the pending stack; EOF, exit, timeout or a protocol error make it Dead; program exit, Closing then Closed. Dead is final: every use raises `LangCrashError: language 'py' is not running (stopped earlier: <why>); languages are not restarted`, and SpawnFailed re-raises its `LangNotFoundError`. Its releases are dropped; its blocks stay `Loaded`.

### 8.3 Spawning and child processes

A worker gets the host's cwd and env plus `spec.env`, piped stdin and stdout (or 9.9's fds), inherited stderr. A spawn error is `LangNotFoundError: could not start '<path>': <OS message>`. Every child gets `setsid()` and `PR_SET_PDEATHSIG` SIGKILL (bound to the spawning thread, which therefore outlives it: the interpreter thread, or a helper that waits for it, 1.3). `kill_tree`, every kill: `kill(-pgid, SIGKILL)`, then each process of the child's session (`getsid` over `/proc`). Exit is seen with `WNOWAIT`, then `kill_tree`, then `wait()`.

### 8.4 Handshake

One deadline, `startup_timeout` (default 30 s; 0 = none), set once the worker is spawned, covers `hello` and the `init` reply. A `hello` version below 7.2's minimum: `LangNotFoundError: Python 3.9.6 at <path> is too old (needs 3.10+)`. An `init` `err`: `LangCrashError: language 'py' failed to start: <message>`. Early EOF: `LangCrashError: language 'py' exited during startup (exit code 1); see its error output above, if any`, plus clauses (`wrapper_note`, `startup_variables`, `limit_fix`). Deadline: `TimeoutError: language 'py' did not start within 30 s (<path>); raise [lang.py] startup_timeout if it is only slow`, plus `limit_fix`'s clause.

### 8.5 Requests and call_timeout

Before a request the host checks the child and the depth limit and sends queued releases (not those it names). The watchdog keeps a stack of timers; only the top one runs. Each request pushes one with `call_timeout`; an inbound `call` pauses it until its reply, so only the innermost pending host→worker request is timed; in-process calls never are. A worker that was told that no input is there yet (9.3) waits for it itself, and isn't timed until it asks again (`Pending.waits`). Stopped time (Ctrl+Z, sleep) is skipped. Expiry kills the tree: `TimeoutError: a call to 'slow' in language 'py' exceeded call_timeout (5 s); the language was stopped`.

V2 and the Python and Node.js workers wait for the next frame awake for about 50 µs before they sleep, so that a call isn't two sleeps and two wake-ups (`UntilExit`, `recv`). When four waits in a row ended asleep, as with one CPU for both sides, on a busy machine or where a call takes longer, one in 32 tries it until a frame comes in time again.

### 8.6 Crash detection

EOF, a pipe error, exit or a fatal protocol error kill and reap the worker. After an EOF or a pipe error it first has 1 s to end by itself: only its own exit status says why it ended. The pending request gets `LangCrashError: language 'py' (pid 4242) exited during a call to 'ratio' (exit code 3); see its error output above, if any`; an idle death shows at the next use as `… exited while idle (exit code 1)`. EOFs from an interrupt aren't reported.

### 8.7 Shutdown and interrupts

On an orderly exit each live session, newest first, gets `bye` and stdin EOF. The drain forwards `out` frames and gives each worker 1 s (`GRACE`), 10 s at most in all (`BUSY_GRACE`): the time a thread of it was ready to run and waited for a CPU doesn't count (`Ending`, from `/proc/PID/task/*/schedstat`: a busy computer, or one that runs it only when idle), but a second of CPU time ends it too, as its own threads can wait for each other. Stopped time (Ctrl+Z) doesn't count either: no look at them stands for more than 200 ms. Those whose output has ended have a second to end by themselves, as in 8.6, the same one for all (`let_end`). A worker whose second is over is killed then and gets one note, `v2: note: Python was still running 1 s after the script ended (…), and was stopped: …`; the exit code stays. Interrupts and panics send no `bye`.

---

## 9. The VEP/1 protocol

VEP/1 is frozen: any change but a new member that may be ignored (9.1) is a VEP/2, announced by `hello`'s `vep`. Host side: `engines/vep.rs`, `codec/vep`; adapters: `adapters/py.py`, `js.js`, `lua.lua`, custom ones (17.5).

### 9.1 Transport and framing

- Host→worker frames go on the worker's stdin, worker→host on its stdout (or 9.9's fds). Worker stderr is never parsed.
- A frame is one compact UTF-8 JSON object, `t` first, ended by a single `\n` (control characters in strings escaped). Readers split raw bytes on `\n` only; one `\r` before it is tolerated.
- **64 MiB per frame, both ways.** The host won't send more (`ConvertError: value too large to send to language 'py' (70 MiB, limit 64 MiB)`); a longer incoming line is fatal (`ProtocolError: frame from language 'py' exceeds 64 MiB`). Adapters never send more: a reply becomes `err` `MarshalError` (9.6), a stub call raises `ConvertError`, `out` text is chunked.
- An adapter exits 0 on stdin EOF or broken stdout (lua dies of SIGPIPE there), 2 on an unparseable line or unexpected reply.
- Unknown members are ignored; an unknown `t` is fatal from a worker, and an adapter answers one carrying an `id` with `err` `ProtocolError`.

### 9.2 Frame catalogue

| `t` | Dir | `id` | Members |
| --- | --- | --- | --- |
| `hello` | W→H | – | `vep`, `version`, `pid`, `caps` |
| `init` | H→W | yes | `project_root`, `argv`, `caps`, `terminals`, `stdin` |
| `load` | H→W | yes | `unit`, `kind`, `lang`, `file`, `line`, `source`, `args`, `imports`, `exports`, `want_value` |
| `module` | H→W | yes | `unit`, `name`, `from`, `names` |
| `call` | both | yes | `target`, `args` (array), `kwargs` (object), both always present |
| `op` | H→W | yes | `op`, `h`, and `name`/`key`/`value`/`n`/`pairs` as needed |
| `ret` | both | echoed | `value`; for `load`/`module` also `exports`, `missing`, optional `names`, `hint` |
| `err` | both | echoed | `error` (9.6) |
| `out` | W→H | – | `stream` (`"stdout"`/`"stderr"`), `text`, optional `error: true` |
| `release` | both | – | `h` (H→W: handle ids) or `fn` (W→H: callable ids) |
| `bye` | H→W | – | – |

`init`, `load`, `module`, `call` and `op` are requests: each gets exactly one `ret` or `err`. A session is `hello`, `init`, requests, `bye`. In `op` and `call` targets `h` is the bare id.

### 9.3 Handshake: `hello` and `init`

- `hello` comes before any user code. `vep` must be `1`, else fatal (`ProtocolError: language 'py' speaks VEP/2; this V2 speaks VEP/1`). `version` is the interpreter's (8.4 checks it); `pid` its own pid, or `0`.
- `caps` are strings: `modules`, `handles`, `kwargs`, `reverse` (17.5); others are ignored. py sends all four, js and lua all but `kwargs`.
- Before `hello`, stdout lines that aren't a JSON object, and text before `{"t":"hello"`, go to the host's stderr. Any other first frame is fatal: `ProtocolError: language 'py' sent 'ret' before hello`.
- `init` is always the first request, answered with `ret` `null` (an `err` kills the worker). Its `caps` are the host's extras (`[]`; `buffer` is reserved). `project_root` is the canonical folder holding `v2.toml`, else the entry script's. `argv` is the entry script's path, as in `load`, and its arguments, what `args()` gives (5.10): the blocks' `sys.argv`, `process.argv` (after Node's path) and `arg`. `terminals` is `{"stdout": [columns, rows], "stderr": null}` (`null`: not a terminal).
- `init`'s `stdin` is a callable (`fn` tag; `null` without `reverse`) through which blocks read V2's standard input (`stdin::FOR_BLOCKS`). `"some"` gives the next bytes, 64 KB at most, waiting until some are there, and no bytes at the end; `"ready"` the same without waiting, `null` when none are there yet; bytes, which an adapter gives back, come next again (`null`); no bytes say that a wait after `null` is over; `true` says that js is about to set raw mode, `false` that it has ended it (9.9).

### 9.4 Units: `load` and `module`

- A block's `unit` is `"<FileId>:<byte offset of @>"`; a module's `"<canonical tag>:<name>"` (`py:statistics`; ts uses js; a JS path, `./x.js`, as its absolute path), one per module per session. `module`'s `name` is the selector's names after the tag joined with `.`.
- `imports` entries are `{"as","unit","name"}` (plus `route` for a block unit): that same-session unit's own object once it has loaded (13.7); or `{"as","route"}`: a stub for a host route (13.6).
- The reply carries `value`, `exports` (`{"name","kind","value"?}`; `kind` `"func"` or `"value"`, `value` only for constants, copied at load) and `missing` (names not defined; the host raises `ImportError`). A module's reply may add `names` and `hint` (malformed ones count as absent). A foreign syntax error is `ForeignError` with `foreign_type: "SyntaxError"`.
- The host never sends `module` without the `modules` cap.
- The Python and Lua adapters have one unit from their start, `operators`: V2's operators as functions named by their signs, and `unary -` (11.7).

### 9.5 `call` and `op`

`target` is `{"unit","name"}` (host: a Proxy call, looked up on arrival), `{"h"}` or `{"h","method"}` (host: a handle or its method), `{"route"}` (worker: an inner `@import`'s route) or `{"fn"}` (worker: a callable it received). An adapter answers a host `route`/`fn` call with `err` `ProtocolError`, and the host an unknown `route`/`fn` id with `err` `ProtocolError: unknown callable id 42`; 9.11 has the `call`s that are fatal.

`op` (host→worker, only with `handles`): `getattr {h,name}`, `setattr {h,name,value}`, `getitem {h,key}`, `setitem {h,key,value}`, `len {h}`, `iter {h,pairs?}`, `next {h,n}`, `str {h}`, `value {h}`. `setattr`/`setitem` answer `null`, `iter` `{"it":<h tag>,"mapping":bool}`, `next` `{"items":[…],"done":bool}`.

### 9.6 `ret` and `err`

`err.error` has `type` (the host sends any V2 kind, and takes from a worker only `ForeignError`, `ImportError`, `NameError`, `ValueError`, `MarshalError`, `ProtocolError` or `Error`; VEP/1 is frozen, so `MarshalError` stays the wire's name for V2's `ConvertError` both ways, `engines/vep.rs` `kind_from_wire`/`kind_to_wire`, and the adapters' `V2Error` says `ConvertError`), `message`, `foreign_type` (class or `null`), `trace` (`{"file","line","col","func"}`, innermost first, `col` in code points or `null`), and optionally `cause` (≤ 8 deep), `text`, `v2` (a passing V2 error's `error` tag), `data` (≤ 32 simple fields) and `hint`. Any other `type` becomes `ForeignError` with `foreign_type` set to it. With `v2` the host restores that error. The adapter's `hint` wins over the host's for `ForeignError`, `ImportError` and `ConvertError`, and is ignored for the others. A name that a block's code lacks gets the host's (`hint_missing_name`): how V2's name goes in, by the scope of a block being run or, for a function V2 calls whose own frame is the innermost and whose block exports, by its file's top level; else the block that exports or defines it: by `@import` for a function, else through V2, as an argument. When a worker's `call` fails, the host's `err` carries `v2` with a per-session `ref`; adapters raise it as `V2Error`, so uncaught it comes back as it was, with the frames of the language it passed between the callback's and those below the request (`foreign_error_at`).

### 9.7 Ids, depth and the re-entrant loop

- Each side numbers its own requests from 1 per session (u64, never reused); replies echo the other side's id.
- A reply must answer the receiver's innermost outstanding request, else fatal (`… reply to request 7, which is not the innermost pending request`).
- `xdepth` counts crossings in progress across engines (requests, served calls, native calls, C callbacks, `host_call`s). The 65th raises `RecursionError: cross-language call depth limit (64) exceeded`.
- While awaiting a reply, the host (`Interp::await_reply`, from `Interp::request`) serves the worker's `call`s (its timer paused), prints `out` and applies `release`; anything else is fatal. `exit()` inside a served call sends no reply.
- Request handlers catch everything: `sys.exit()` and `process.exit()` become errors, never the worker's end.

### 9.8 When a worker may call V2

Only while the innermost entry on the adapter's stack is an executing host request, from its dispatch thread, never from a forked process; else the stub raises a `V2Error` (type `Error`) and sends nothing. `call` results and `load` values are awaited when awaitable (py at any depth; js only at stack depth 1), `op` results never; an await that can't run is `err` `Error`.

### 9.9 Output and worker stdio

- py moves the protocol off fds 0 and 1 (fd 0 → V2's stdin, which comes as `V2_STDIN_FD`, fd 1 → stderr). Node and Lua get it on fds 3 and 4 (`protocol_fds`; `V2_VEP_FDS=3,4`, which js removes and lua, which can't, keeps from its children), fd 0 V2's stdin, fd 1 the host's stderr. A custom adapter without `dup2` keeps fds 0 and 1 and must wrap its language's output and input.
- Language-level output goes as `out` frames in program order, before the request's reply; fd-level output goes to stderr. Blocks see `init`'s `terminals` as theirs.
- Input: `sys.stdin`, `process.stdin` and `fs` on fd 0, and `io.read` read V2's stdin through `init`'s `stdin`, a chunk at a time, and give back what no code has read before each reply and each call into V2, so V2 and blocks take turns to the byte. What reads fd 0 itself (a program that a block starts, `os.read(0, …)`, a forked child) goes on, in a terminal or a file, after what V2 has given out, the adapter's chunk too; what V2 holds of a pipe (5.10) it misses. Started in the background of the terminal on stdin, a worker or a program (17.3) has the null device there: in a session of its own nothing would stop it, and it would take what is typed for the shell. The worker keeps that after `fg`: what V2 reads for it is the terminal's, and js opens that itself for its prompts (`openInput`), but getpass finds none, which is an error (14.3). When a block asks while V2 is in the background, V2 stops first until it is in front, as at its own prompt (`wait_for_foreground`); where that can't be, as SIGTTOU is ignored or its shell has ended, V2 reads itself, for `"ready"` too, which fails (`IOError`) or stops it, as any program. Nothing stops a program that was reading the terminal at Ctrl+Z: after `bg` it takes the next line typed for the shell.
- py waits for input in `poll`, so that a signal's handler can end the wait; js reads an open of its own of what V2 reads meanwhile, or asks every 50 ms where there is none (a socket), and its event loop runs. The terminal is lent to the block then (`lend_terminal`): Ctrl+C, Ctrl+Z and a closed pipe put back the settings that it changed (getpass's echo), as those of `input(echo: false)` (5.10), and after Ctrl+Z the block has its own again; so does Ctrl+Z for a program (17.3). V2 puts them back too when a program was killed, or a worker that waited for input or had raw mode on or, as something that it started may have changed them, any worker while stdout is the terminal (`terminal_back`; in `v2 x.v2 | less` the pager has it). At readline's prompt Ctrl+Z is a key, for which Node stops its own process: js stops V2 instead, which stops its workers. Ctrl+C is one too, for which readline closes the prompt unless it has a `SIGINT` listener, and a script of Node's ends: js interrupts V2 then (`interrupt`), where others listen for keys too, as a library's menu, only if nothing else goes on; and for a SIGINT that the block's own code raises, as ora does for that key (the terminal's own never comes to a worker). A KeyboardInterrupt that a Python block raises, as click does for it, interrupts V2 too. Raw mode, in which Enter ends no line of `input()` and Ctrl+C is no signal, is on only while js reads, and for readline only while that asks (14.4): on before V2 is asked and before readline's prompt shows, off before each reply and each call into V2 (`rawMode`). As it goes off, js reads what came in it, whose Enter is a `\r` and would end no line for V2. A key that is typed during a call into V2 comes as without raw mode: an Enter is a `\n`, and a Backspace has edited the line. It goes on neither while V2 is in the background (`/proc/PPID/stat`), when the terminal is the shell's and nothing would stop js, in a session of its own, nor between two requests, when it is V2's: once js reads, then. js tells V2 before it goes on and when it is off (`tell`), so V2 has seen the settings before, and puts them back however V2 or the worker ends, also where stdout is no terminal (`RAW_MODE`). After Ctrl+Z the shell has changed them, where Node would change nothing twice: js sets raw mode off before it goes on again (`stale`), if it was on at the SIGCONT that V2 passes on. Node sets the terminal at its exit as it was at Node's start: when that is, or was, as the shell has it, js closes what Node would set before (`leave`). V2 tells it that it started in the background (`V2_BACKGROUND=1`, which js removes): once js runs, `fg` may have come.
- A js action block that reads on when its code has ended, and gives no Promise, is answered once it reads no more (`readOn`): once no more wait for input than before it (`reads`: calls of `fs.read`; readline's open interfaces and what those are asked; listeners of `process.stdin` for data, keys and the end, unless it has had its `unref()`), or nothing is left in the event loop. An uncaught error is the block's meanwhile, and so it is while a Promise is waited for if anything reads, or what got the input threw it (`uncaught`): a key listener that throws would leave V2 in raw mode, where Ctrl+C is a key. In a nested call, where nothing can be awaited (9.8), and in a definition block, which may read for what it exports, the listeners stay, and get input while JavaScript runs.
- Adapters write frames only during a request or `bye`, flushing output at a newline, a size threshold (64 KiB), a flush and before any other frame; js also at every write.
- The host prints `out` text through `Out` (stderr after flushing it); `error: true` turns exit 0 into 1.

### 9.10 `release` and `bye`

`release` lists one id per dropped reference; no reply, unknown ids ignored; the host sends none without `handles`. Finalizers only queue; the queue goes as one `release` before that side's next frame, the host's minus ids that frame names (an adapter keeps the stubs a frame names alive until it is written). `bye` comes on every orderly exit, possibly into a blocked stub: the adapter flushes, runs the language's exit handlers, flushes again and exits 0. One that comes into a blocked stub never unwinds through user `except`/`finally` code. With no call waiting, js first runs its event loop until nothing is left (timers, promises), within 8.7's time.

### 9.11 Malformed input and `ProtocolError`

A fatal error kills the worker and raises `ProtocolError: language 'py' broke the protocol: <what> (got: <first 80 bytes, escaped>)`, or 9.1's or 9.3's message. Fatal: a line that isn't a JSON object, invalid UTF-8, a lone-surrogate escape, over 64 MiB or nested past 1,000; a bad first frame or `vep`; an unknown `t` or a missing or mistyped member; a reply out of order; a frame a worker may not send (a second `hello`, `init`, `load`, `module`, `op`, `bye`, a `call` to `unit`/`h` or without `reverse`, an `h` tag without `handles`); a bad `$v2` tag, an `int` tag outside i64, nesting past 256. Not fatal: an unknown `route`/`fn` id as a `call`'s target (in an `fn` tag it is fatal); an adapter's `err` `ProtocolError`.

### 9.12 Why it cannot deadlock

One thread of control spans all processes. The host writes only to reading workers; a worker writes only during a request, while the host reads it.

---

## 10. Codec and marshaling

### 10.1 One codec

`codec/` turns V2 values into JSON and back: serde_json in a plain mode (`from_json`, `to_json`, `V2_ARG_*`, compiled reverse calls; no tags) and a VEP mode with `$v2` tags (`Wire`). A byte scan refuses nesting past 1,000 before any other error, and for `from_json` integers outside i64 too; `from_json` parses first and scans only when that failed or read a float of 2^63 or more. `serde_error` puts serde_json's errors in plain words, and at the last character that was read: a line break is the last one of its line, so a string without its closing quote is reported on its own line. A list or dict gets room for as many items as the longer of the last two that deep had, if at most 15 (`Lengths`): rows are mostly alike. One that gets more grows from there, and gives room back, to have no more than one that grew from nothing (`more`, `fit`). VEP then enforces 256. Decoding is top-down (never `object_hook` or a reviver). A failed encode rolls back its callable counts.

Plain data needs no tree of JSON between the text and the values: `json::plain_text` writes a list or dict, and `plain_frame` reads a `ret` or `call` that has only 9.2's always-present members. Either gives up at the first thing that isn't plain (a tag or what needs one, a cycle, level 257, another member), and the tree's code then does it from the start, and words the errors. The py and js adapters take the values of a frame without `"$v2"` in its text as they are; lua always converts them, as its lists and dicts are marked tables (10.9).

### 10.2 Numbers

An `Int` within ±(2^53−1) is a JSON integer, else the `int` tag; a `Float` always has `.` or an exponent; NaN and ±∞ use the `float` tag. A literal without `.`/`e`/`E` that fits i64 decodes as `Int`, else `Float`; `-0` as `Float` too. Adapters send integers outside i64 as handles.

### 10.3 `$v2` tags

A `"$v2"` member in a value position makes a tag: `h` (`id`, `type`, `callable`), `fn` (`id`, `name`, `params`, `more`; or `unit`+`name`; or `route`), `int` (`v`), `bytes` (`b64`), `float` (`v`: `nan`, `inf`, `-inf`), `error` (`type`, `message`, `data`, `lang`, `foreign_type`, `file`, `line`, `col`, `trace`, `cause`, `ref`; one that passes through, 9.6, has at most its first 10,000 frames there), `dict` (`v`: a dict with a `"$v2"` key) and the reserved `buffer`. An unknown or malformed tag is fatal on the host.

### 10.4 Strings

A lone surrogate in a value is `ConvertError: string contains an unpaired surrogate (U+DC80) at index 12`; in text it becomes U+FFFD. Lua strings that aren't UTF-8 are treated the same way.

### 10.5 Containers

Lists and dicts are copied both ways. Nesting past 256 is `ConvertError: value nested deeper than 256 levels` (adapters send level 257 as a handle). A cycle is `ConvertError: cannot send a list that contains itself` (adapters send the repeat as a handle). Errors name the path, `(at args[0]["when"])`.

### 10.6 Python

Python → V2: `None`, `bool`, ints (outside i64: handle), floats and `str`, their subclasses, any other `numbers.Integral` and numpy's bools and floats too, exactly `bytes`, exactly `list`/`tuple`, exactly `dict` with `str` keys, stubs and `V2Error`s convert; everything else, a subclass of `bytes` or of a container included, is a handle.

A list or dict of 16 or more goes a level at a time (`encode_plain`: 3 to 10 times as fast) when all in it is plain, else item by item, which words the errors. Another thread or the value's own code may change a container meanwhile, so a dict, and in `encode_plain` a list too, is copied in one step before it is looked at.

### 10.7 JavaScript

JS → V2: `null`/`undefined`, booleans, numbers (integral ones within i64 as ints), `bigint` within i64, strings, `Uint8Array`, arrays, plain objects without own functions (stubs don't count), stubs and `V2Error`s convert; everything else is a handle.

### 10.8 Named arguments

Named arguments travel in `kwargs`, only to sessions with the cap; others get `ArityError: js functions take positional arguments only (got 'color')`.

### 10.9 Lua

`null` is `nil` alone and `V2.null` in containers: a userdata, whose reads (`x.y`, `#x`, `pairs`) are an empty table's; lists and dicts are tables marked `V2.list`/`V2.dict`. An unmarked table without a metatable converts as a list (keys 1..n), a dict (string keys, sorted; no function, V2's included, among the values) or `[]`; `V2.bytes`, `V2Error`s and stubs convert too; any other table is a handle, as are other functions, userdata and threads.

---

## 11. Handles

A handle is V2's `(session, id)` for an object that stays in a worker (`engines/handles.rs`), made only by sessions with `handles`.

### 11.1 Worker-side table

hid → object and count, plus an identity map. Sending reuses a live id or takes the next (never reused) and counts one host reference; each released occurrence subtracts one, and the entry goes at 0. An unknown id in an `op` or call is `err` `ProtocolError: unknown handle id 7`.

### 11.2 Host side and releases

`HandleRef { session, tag, id, type_name, callable, releases, pointee }`: one per decoded tag, or a native pointer (no `releases`, 16.6; `pointee`, 16.8). `Drop` only queues the id (9.10). A dead session's queue is never sent.

### 11.3 Operations

Attribute, item, `len`, `str`, call and iteration map to 9.5's frames; `h.m(…)` in call position is one `call {h, method}` (`Interp::call_method`, `handle_call`). Exceptions become `ForeignError`.

### 11.4 Iteration

`for x in h` sends `op iter`, then `op next` with `n: 64` until `done`. Only what iterates without running user code returns several items per `next`: built-in containers, numpy's `ndarray`, Lua tables without `__pairs`.

### 11.5 `to_data(h)`

`op value` converts the object in the worker to plain data (depth 256), trying `to_dict` and `tolist` (py and js; Lua copies a table by 10.9's rule, its metatable ignored); what can't convert is a `ConvertError` naming a block that would. For an item, py and js name one when the object's items all have its type, else what to do with each such item; lua says only where the item is.

### 11.6 Callable handles, identity, diagnostics

Foreign callables returned as values are `callable` handles. To `eq` (5.2) handles are equal iff session and id match. `type(h)` and diagnostics never contact the worker.

### 11.7 Operators and invalid uses

`ops::binop` and `ops::neg` know V2's own values, and fail on a handle. Only then, on that cold path, the interpreter looks whether another language can say what comes of it (`ops::asked`: the left operand's if that is a Python or Lua object, else the right's; of `in`, Python's object on the right): `Interp::ask_operator` and `ask_neg` `call` the function of the operator's name in the unit `operators` of its adapter (9.4), with the operands as arguments. So an operator on V2's own values costs nothing more. The adapters' comparisons and `in` give a bool, and `not in` is `in` turned round. V2 answers by itself, without asking:

- `==` and `!=` of the same object, and of one with `null`, a function, an error or a handle of another session;
- anything else with a `null`, but not `null in h`: the TypeError says where that came from (5.3); and Python's `"%s" % h`, how V2 writes it.

`eq` never asks, so in a list or a dict (also for `in` and `index_of`) an object is equal to itself only. A `+` with a text on one side that the language refuses for its types (Python's TypeError, Lua's `attempt to …`) has the hint how text is joined, and a comparison whose answer is `ambiguous`, as numpy's and pandas' are, a block that compares item by item.

Operators on the other languages' handles, slices, dict keys and `to_json` are a TypeError (`handle_hint`). A non-callable handle sent to another session: `ConvertError: this handle belongs to language 'py' and can't be passed to 'js' — convert it with to_data(h) first`; to native code too. After its session died, `LangCrashError`.

### 11.8 V2 callables inside workers

A V2 function sent to a session is registered in its callable table and sent as an `fn` tag; the worker keeps one stub per id and releases it when collected. Calling a stub sends `call {"fn": n}`. A stub sent back decodes to the original function.

### 11.9 Leaks

Cross-process cycles are never collected. V8 finalizes stubs late; the js adapter's idle turn and forced `gc()` bound it.

---

## 12. Block execution

Host: `engines/units.rs`.

### 12.1 Reaching a block

Definition blocks keep a state in `Interp.units` and load once, never retried; action blocks run on every reach, fresh. `exec_block`:
1. State: `Loaded`/`Waiting` → `null`, args unevaluated; `Failed(e)` → `ImportError: block 'stats' failed to load: <message>`; `Loading` → `ImportError: block 'stats' is still loading (reached again during its own load)`; else `Loading`.
2. Resolve the engine (a compiled block's only when the build cache hasn't got it, 15.1). 3. A run engine with `@export` or `@import`: `ImportError: @{tag} blocks cannot @export or @import — '{tag}' is a run language`.
4. Args, left to right. 5. Inner imports → `imports` entries (13.7). 6. Dispatch: `load`, ch. 15 or 17.3.
7. Register exports, `Loaded`; an error in steps 2–7 is stored as `Failed`, then thrown. 8. Value: `ret.value` with `want_value`, compiled or run stdout (6.3), else `null`.

### 12.2 The `load` frame

`source` is the dedented body, directives blanked, no values inserted. A `definition` is sent once, kept until `bye` only if `missing` is empty; an `action` is dropped after its reply, and its `unit` isn't unique across recursion. A non-empty `missing` is `ImportError: @export lists 'typo' but block 'geometry' does not define it`. Arg names must be the language's identifiers; args bind before imports.

### 12.3 Python load

Each unit is a fresh module (`__v2_<unit>`, no dot), parsed with `line − 1` blank lines prepended, so tracebacks show `.v2` lines, and under the `.v2` path, so warnings name the file. One with a syntax error is parsed again under a made-up name: with a file it can open, CPython counts the error's column on the file's line, not on the body's. A top-level `if __name__ == "__main__":` is a `SyntaxError`. `@export *` takes the unit's own classes and functions, not `_` names.

### 12.4 JavaScript load

Each unit is its own `vm` context, `require` rooted at the `.v2` file. Node, packages and V2 make their values in the main realm: in a unit whose text has `instanceof`, the context's built-in classes (`CLASSES`) take the main realm's values too, by a `Symbol.hasInstance` that leaves a subclass exact. Exports are read by getters that see `let`/`const`/`class`, a name that is none of these, or that JavaScript has itself (`escape`), from `module.exports`, with that object as `this`; `@export *` takes new function properties without `_` names.

### 12.5 TypeScript

ts blocks run in the js session after `module.stripTypeScriptTypes` (positions kept). Non-erasable syntax is a `ForeignError` `SyntaxError` with a hint.

### 12.6 Foreign positions to .v2 positions

Adapters report `.v2` lines; in a block's body the host turns the column, which is the body's, into the file's (2.3). A syntax error that a language puts at the end of its input, below the code, is where the body's last line with code ends (`codeEnd`, `code_end`): the line below can be the next block's.

The py adapter's traces leave out its own frames and the import machinery's. On PyPy the adapter's own errors and hints read as on CPython; PyPy's messages differ (DOCS 5).

### 12.7 The waiting line

A language starts only when needed; once its session exists (`Dead` too) it is running and nothing of it waits.
- `Interp.line` holds, in program order, what waits: top-level definition blocks with no args and no inner `@import … from v2`, and eligible `import`s (13.4) from a package, or whose names are all in `Waiting` blocks. Compiled blocks and `import`s from them wait too, but have no place in the line: the first call, or a use that can't wait, loads the block (`load_waiting`). At reach, step 3 of 12.1 runs first.
- The first need (a block that can't wait, a waiting name used, a route resolved) starts the session (`session_for`) and runs the line, repeatedly taking the first place whose language runs. `xdepth` is saved, zeroed and restored around each place. A failure doesn't stop the line; the first error goes to the need; `exit()` stops it.
- A waiting `import` binds `Callable::Waiting`, settled at first use (`Interp::settle`), its errors raised at the `import` (`Interp::run_for`).

## 13. Import resolution and routing

`engines/imports.rs`.

### 13.1 Selectors

DOCS 6.2's table (`Selector`). js and ts are one engine (`Interp::engine_key`). When a selector's first name is no tag, `selector_hint` says what to write for what its form means: a block's label, another `.v2` file or a Python module.

### 13.2 Loaded units' exports

`Interp.units` keeps loaded units' exports (Proxies, native callables, constants), never removed.

### 13.3 Resolving a name from a block selector

A use that can't wait first starts the languages of the `Waiting` blocks `sel` matches; one that can only fail starts nothing (`certain_failure`). A candidate (a definition block `sel` matches, reached or not) **provides** `name` if its `@export` lists it, or it is `Loaded` and its `*` took it.
1. No candidate: `ImportError: no block in this file is labeled 'stat'` (or `… exports nothing …`), with a did-you-mean.
2. `hits` = the candidates that provide `name`. 3. One `Loaded` hit: its entry.
4. Several: `ImportError: Import of 'mean' from '@py' is ambiguous (exported by blocks 'stats' and 'calc') — use @py.stats or @py.calc`.
5. One not `Loaded`, or no hit but a `*` candidate that isn't `Loaded` (it may take `name`): `ImportError: block 'stats' has not run yet — move this import below it`, `… is still loading — …` or `… failed to load: <message>`.
6. Else `ImportError: 'x' is not exported by 'stats'`, with a did-you-mean. If `x` is the package's own name (its path's last part, whatever its capitals and `-`), or stands without braces in a JavaScript import that got no other hint: how its default export, or the module itself, is imported (`not_exported`); in a block of the package's language, by that language (`own_import`).

### 13.4 Binding into the V2 scope

An `import` from blocks or packages binds like `const` and re-resolves each run unless it waits. It may wait only as a direct file statement whose names are only called (`n(…)`, or `n.y`/`n.y(…)` for `sel as n`), not named by a block's `@import … from v2`, and outside the entry file starting with `_`; so nothing else meets a `Callable::Waiting`. Foreign functions become `Callable::Proxy`; member use of a py, js or lua one reaches the object (`Interp::members_of`).

### 13.5 Module units

One unit per module per session, imported once (a bare name's first import wins). Only bridged engines with `modules` take them (`ImportError: module imports need a language with an adapter — 'c' is compiled`). Missing modules get hints (`missing_package_hint`, `npm_hint`), a @py or @js block's own `import` or `require()` of one too (`package_hint`, `block_module_hint`). Python says the same of a package and of a file of your own that aren't there, so the hint names both. In a built program it names the Python it uses: there may be no `v2 doctor` there.

### 13.6 Routes

`Interp.routes` holds `Target(f)`, `Pending` (resolved by 13.3 or 13.5 when called, staying `Pending` while that fails) or `V2` (the file's top-level name, looked up each call). One route per importing unit and directive item; a re-run action resets them to `Pending`. Never released.

### 13.7 Imports inside blocks

A block imports names only (`@import f from SEL`, `@import { … } from SEL`), no whole module. A same-session block export is `{"as","unit","name","route"}` and a module attribute `{"as","unit","name"}`, each bound to the target itself once loaded; anything else is `{"as","route"}`. Errors no later load can fix (13.3's, `'x' is not a top-level name in main.v2`, `'x' is a constant — pass it in as a block arg`) are raised at load; calling a stub whose block hasn't loaded is `ImportError: block 'b' has not run yet — 'f' can't be called before it loads`.

---

## 14. Built-in adapters

`src/adapters/py.py`, `js.js`, `lua.lua`: the worker side of ch. 9–13.

### 14.1 Distribution and launch

Embedded (`include_str!`, `src/adapters/mod.rs`), written create-new, 0600, to `<run>/adapters/`; never read from the project or `PATH`. `boot.py` (`py_boot.py`) loads py.py's compiled code from `~/.v2/cache/adapters/py-<k>-<magic><flags>.code` (`k`: 16 hex of sha256(py.py)), named in its `CACHE` line, never the environment. Argv: `<python> -B -u <run>/adapters/boot.py` (`PYTHONUTF8=1`, `PYTHONIOENCODING=utf-8`); `<node> --disable-warning=MODULE_TYPELESS_PACKAGE_JSON <run>/adapters/js.cjs` (first `--experimental-strip-types --disable-warning=ExperimentalWarning` on a Node before 22.18, or 23.x before 23.6); `<lua> <run>/adapters/lua.lua`.

### 14.2 Shared skeleton

- The loop, its replies and its ends: 9.1, 9.2, 9.7, 9.10.
- A stub calls V2 only while a host request is on top: else `V2 function 'progress' called outside an active V2 call`.
- py's `send` holds a lock (`_send_lock`), as a block's other threads print too (js and lua have none); a reply over 64 MiB becomes `err` MarshalError (V2's ConvertError). Finalizers only queue releases.
- `err.error` has a `trace` (12.6), never `text`.

### 14.3 py.py

Under `if __name__ == "__main__":`. Imports its stdlib before project folders join `sys.path`, without `inspect` and `traceback` (8 ms); then `gc.freeze()`, so no collection goes over what start-up loaded, the ones at Python's end included; SIGINT ignored. An error's `cause` is its `__cause__`, else a group's first exception, else its `__context__` unless suppressed; its `message` ends as Python prints it, with `Did you mean: …?` (3.12+, from Python's own `traceback`, imported then: `own_traceback`; a packed program has it only when its trial run met such an error) and the notes (3.11+), a line each. `sys.stdin` is a `TextIOWrapper` as Python makes it on Linux, which changes no line ends, with `surrogateescape`: what it has read ahead, 8 KB, goes back as the bytes that came (`give_back`). Once a block has used its `buffer`, `detach()` or `reconfigure()` it takes a line at a time (`Text`), as what another decoder, or a stream of the block's own over `sys.stdin.buffer`, holds couldn't go back: the rest of a line it has begun is still lost there, and what `codecs.getreader` keeps, which reads by characters. As a subclass it costs `for line in sys.stdin` 20 ns a line, and by lines 1 µs. It gives C's `readline` whole lines while there are any, which would lose the start of one if a handler raised as it reads on (`readinto`). Only the dispatch thread reads it. It waits where that is non-blocking too, as a program that shares it, or asyncio, may have left it. Where V2 has a terminal that isn't its standard input, getpass's fallback, which reads the next line of that, is an error (`Input.fileno`, which getpass asks first); without any terminal it stays.

A signal's handler may run between any two steps of the adapter's own, and one that raises there, as for a time limit, would leave a lock taken, half a frame sent, or an answer that nobody waits for. So a block's handlers (`Handler`, which `signal.getsignal` doesn't show) wait while the adapter writes or takes what came, which is a moment (`_busy`), and then run one after the other; while V2 works they run at once, and what one raises comes out of the call when V2's answer is there (of standard input's the next read gets it, the end too, and V2 is told that nobody waits: `readinto`); and what one raises while no block runs is told, as a thread's exception is. They wait for the end of `input()` too, but not while that waits (`careful_input`, from the first handler on): it is C, and drops what the streams' `flush()` and `fileno()` raise, which are Python here. `SystemExit` ends Python at once.

### 14.4 js.js

Wraps the stdio getters, `console`, `fs` on fds 0–2 and `child_process` stdio before anything touches them; `process.exit` throws, and stops V2 with a SIGINT when the last key was Ctrl+C (`ctrlC`), as a key listener does and what follows a cancelled question. An error's `cause` is its `cause`, else an `AggregateError`'s first error; Node's `ERR_UNHANDLED_ERROR`, for an `error` event nobody listens for, is reported as the event's own error (`emitted`), which Node wraps because it is another realm's (12.4). `process.stdin` is a `Readable` over V2's (`inputStream`), on a terminal Node's own, for `setRawMode` and the keys that prompts read, with its reading replaced. Readline gets a line at a time, and only while an open interface asks (`asked`: a question, a `line` listener, a `for await` whose loop waits for the next one), as it drops what comes when nobody does; which interfaces are over `process.stdin` a setter for `input` on their prototype tells (`forPrompts`), and closing one, for which Node pauses the stream, lets the others go on. A listener that a block leaves gets nothing between two requests, and a stream that nobody takes from is as new for the next but for its encoding; one that has ended is a new one there (`over`), and in the same request stays the one that has ended, as in Node. `fs.close` leaves descriptor 0 open, which Node closes when a stream over it ends (26). A line that ends in the last `\r` of what V2 gave asks for its `\n`; when a pipe's writer cuts between the two, the next reader gets an empty line, as in Node. `fs.promises` reads `/dev/stdin` itself: a wrapper for it would load it at each start (0.7 ms). Never-settling Promise: `the block's value is a Promise that can never settle: nothing is left for it to wait on`, with `standard input has ended, and` before `nothing` when the request has read to the end. `gc()` after 200 stubs (`GC_AFTER`), got at its first use, with V8's flags put back at once: while they differ from Node's, V8 refuses Node's compiled code of its built-ins (2 ms more for each one a block requires).

### 14.5 Custom bridged adapters

May port any of the three files (17.6); map lines with a `line - 1` offset; `col: null` when unknown.

### 14.6 lua.lua

Protocol on `V2_VEP_FDS`, else stdin/stdout. `io.read`'s formats are the adapter's own (`read_formats`). `os.exit(n)` raises `ForeignError: os.exit(3) can't end V2's Lua worker; …`, and `debug.debug()`, which reads C's own stdin, `ForeignError: debug.debug() can't ask in a block: …`. Value: `return (<source>)` first, its `)` below the code, which may end in a comment; Lua gives the expression's last step that line, so a trace says the code's last one. Lua up to 5.4.4 gives a division by zero the line of an earlier step, 1 for the chunk's first: a trace names no line above the block. A block that no reading makes Lua gets the error of the one that got furthest (`read_until`): as statements, `a + * b` is wrong at its `+`. An error that leaves a `coroutine.wrap` has the caller's place in its text before its own; `strip_where` takes both out, and its own starts the trace. A listed export that is no global is a field of the table the block returns, and becomes a global. `attempt to yield across a call into V2 (the coroutine is still in a V2 function it called)`.

## 15. Compiled blocks: the build bridge

`@c`, `@cpp`, `@rust`, `@zig`, `@go`: no VEP. With `@export`, library mode (a cached library called through 16.7); else program mode. Code: `build/`.

### 15.1 Pipeline

Body → signatures (text only) → generation → cache (a hit needs no compiler) → toolchain (none: `LangNotFoundError`) → build → load and bind, or run. Memoized per run (`Interp::memoized`), failures included.

### 15.2 Exports and inner imports

Functions only: `BuildError: 'f' can't be exported: parameter 1 has unsupported type i128 — write a wrapper that takes and returns numbers, bool, text, lists of numbers or structs, or JSON text`, an ending that a reason with a fix of its own doesn't get (`…: take &str`; `it is generic` gets it); `BuildError: 'f' has several definitions: write a wrapper with a name of its own`; `BuildError: cannot read the signature of 'f' — …`; `ImportError: block 'fastmath' exports 'x', but does not define it as a function`, and ` — write a top-level function that calls it` where the body has `x(`, as a method or a function in a module. `*` skips `main`, `static`, `inline` and unsupported functions, and in C, C++ and Rust those whose shim doesn't compile (`in its generated wrapper: use of deleted function …`; a run finds the list in the cached library, `__v2_unlike`): `ImportError: 'f' was left out of @export * in block 'fast': <reason>`. Inner imports: `@import { a, b as c } from SEL`, library mode only; routes keyed by local name. Reserved: C `v2_`, `V2_`, `__v2`; Rust and Zig `v2`, `__v2`; Go `__v2`, `V2__`.

### 15.3 Signature extraction

A depth-0 text scan per language (`build/c.rs`, `rust.rs`, `zig.rs`, `go.rs`). Integers → `Int`, floats → `F32`/`F64`, `bool`; `const char*` → `Str` (`null` allowed); `char*`, `std::string`, `String`, `&str`, `[]const u8` and Go `string` results → `OwnedStr`; as parameters all but `char*`, and `&String` → non-null `Str` (`ConvertError: argument 1 ('s', std::string) of 'reversed': null is not a string`). Rich heads (structs, pointers, slices, callbacks): `cdecl::parse_rich_head` reads C's and C++'s, each file's `classify` the others' types; laid out as 16.8. Rust's `Result<T, E>` is its `T`, and its lifetimes are read past (`fn f<'a>`), but `'static` refuses a parameter: V2's copy lives only during the call. In C++ a reference is the pointer under it (`ConvertError: …: a reference can't be null`), but `const T&` of a number or a pointer the value; `std::vector<T>` is a slice (`Param.slice`), copied back when it is `std::vector<T>&`, of strings a slice of `const char*`, as Rust's `&[String]`, `&[&str]` and `Vec` of either are; `std::string_view` is `std::string`, but as a result refused; `std::function` is its function's pointer. An array's size may be an integer `#define`, an enumerator or a C++ constant, and a parameter's own is any. C and C++ aren't preprocessed: a head with an `#if` in its parameter list can't be read; each part of an `#if` starts with the braces that are open at it, and what is open after it is what a part that changed them left (`c::Ifs`); the heads that its parts give one body all count, those of one name as one when V2 takes them alike (`c::lowered`), and in the text above a head the first part that opens or closes such a brace; the braces of `extern "C" { }` count for nothing.

### 15.4 Library mode: generated sources and shims

Generated text holds no `.v2` path or line. Shim: `void __v2x_f(const v2_slot* v2_a, v2_slot* v2_r, char** v2_err)`, called without libffi; `v2_slot` is a union of `int64_t i`, `uint64_t u`, `double d`, `const void* p`. Error slot: `TYPE "\n" LINE "\n" MESSAGE` (a C++ exception's demangled type and `what()`, a thrown text's `const char*` or `std::string` and the text, else `unknown`: `__v2_caught`; Rust and Go `panic`; a Go `error`'s type; a Rust `Err`'s `E` as written, or by `type_name` for an alias (`io::Result<T>`: `io::Error`), and its `Display`, else its `Debug`, which rustc picks in `v2::Shown`; Zig `error`), raised as `ForeignError{lang, foreign_type, message}`, but `V2:KIND` (`V2:ConvertError`) as V2's own error of that kind; the library stays usable. C's and C++'s compiler has the last word on the types V2 read in the text. Before a shim, one line for each type (`layouts`) declares an array of negative size where the type's size, a field's offset or a field's size is another, or only one of the two is a floating type (a struct inside another by the field's path, a callback's types through `__v2_part`: C++ knows them only so). C's own types, which a macro can change, are checked where a pointer leads to them and in a callback; other values the shim converts, and an integer result is read as wide as it can be, not by the size V2 read. A C++ struct must be trivially copyable too. When only such lines fail, the block is generated again without those types (`Generated::unlike`): each is then opaque, as one that V2 can't follow is (16.3), and a function that needs one without a name of its own (C's own, a callback's result) is refused. The library lists them (`__v2_unlike`), and what `*` left out with the compiler's reason (15.2), for the runs that find it in the cache and for a built program (`bind_library`). In C++ a `std::vector<T>&` is a local of the shim, whose items go back into V2's copy (`V2:ConvertError` when there are more or fewer); a returned vector is a `malloc` copy, its strings behind their pointers in the same block, which V2 frees (`__v2_free_bytes`). A Rust `Vec` goes out as it is, one of texts as pointers to C strings that a thread-local keeps until that call. A returned list whose items are bytes (`CTy::is_byte`) is `bytes`: V2 can't make those of a list. Zig panics call the host's `fatal`. A run's Go blocks share one library. `v2.h` holds `v2_host_api { unit, call, last_error }` (Zig adds `fatal`), `v2_call`, `v2_last_error` and one function per inner import; the tail defines `__v2_init`, `__v2_free`, `__v2_flush` (non-zero: its stdout failed). C's and C++'s tail, shims included, is a system header, `v2_gen.h`: the user's `-Werror` doesn't count for it. No handshake: `v2.h` changes the prelude hash; other contract changes bump `v2abi`.

### 15.5 Program mode (no `@export`)

V2 wraps a body without `main` (C's and C++'s is known by its name, however its head is written, but not by `x.main(`, `x->main(` or `X::main(`: `names_main`); one that defines functions, except in Rust, whose `main` may hold them: `BuildError: @c block at main.v2:12 defines functions but no main: add @export helper to call them from V2, or write main to run the block as a program`, with the names that `*` would export, or `*` for more than three. Runs by 17.3. Its `ExitError` is at the body line that its last words name (`stopped_at`), else at the tag: after status 2 the first of Go's trace (`__v2_body:9`, counted from `go::LINE_BASE`), after 101 Rust's `panicked at main.rs:4:18`, after SIGABRT C's failed `assert` (`__v2_body:3`).

### 15.6 The build cache

`k` = sha256 of the JSON `{v2abi: 2, engine, mode, target, command, flags, prelude, source, ordinal, headers[, crates]}`; no compiler version. The prelude is the first generation's (15.4). `ordinal` keeps identical blocks apart. `~/.v2/cache/build/<k>/` holds the artifact and `build.log`; built in `.tmp-*` and renamed in; failures never cached. An entry's time says when it was last used, to the day (`cache::used`). Each build first deletes what nothing used for 60 days (`sweep`: the entries here, the headers of `extern`, cargo's folder, V2's compiled runtime, 23.3) and what is left of builds that never ended, a day after. What is in use then stays, and its time says so (`clear`): an entry that a run holds, by a shared lock on its folder from its first use on (`hold`), and one that a process runs a program from (`/proc/<pid>/exe`). So does a link, which the user made.

### 15.7 Toolchains, command lines, diagnostics

c: `-std=gnu11 -O2 -shared -fPIC -fvisibility=hidden -Wl,--no-undefined -IDIR -Xlinker -rpath -Xlinker '$ORIGIN/beside:DIR' unit.c FLAGS -o OUT.so -lm`; rust `--crate-type cdylib --edition 2021 -C opt-level=2`, or the edition that FLAGS name (`rust::edition`: rustc takes one; from 2024 on V2's own lines have `#[unsafe(no_mangle)]`), with `*` also `-A dead_code` (what it leaves out is used nowhere), and `-C link-arg=-Wl,--strip-debug` unless FLAGS are about debug information or name a linker, which may not know it (`without_debug_info`: Rust's library brings nine tenths of a small block's file in it, and Rust 1.56 has no `-C strip`; cargo strips it itself, from its 1.77 on); zig `build-lib -dynamic -O ReleaseSafe -lc -freference-trace`; go `build -buildmode=c-shared -trimpath -ldflags=-w`, its `go.mod` with the version of that `go`; cpp: c's line with `-std=gnu++17` and no `-lm`, and where DIR has a program, `-iquote DIR` and `-I` a folder of links to the rest of DIR (`links_to_all_but_programs`): the one built from `string.v2` isn't `<string>`. For `v2 build` (`State.moves`), a flag that is a library in DIR (`./libfoo.so`) names a link to it in the build's folder: of one without a SONAME `ld` notes the path as given, and a moved program has none at the old place. FLAGS come after V2's, but give no warning about V2's own lines, a system header's to the compiler (`TAIL`). A `@rust` block with `// crate:` lines is built by `cargo rustc --release --message-format=json … -- -C opt-level=2` on a generated `Cargo.toml`, which has the edition (`cargo_manifest`, `cargo_args`), with `CARGO_TARGET_DIR` `~/.v2/cache/build/cargo`; `// require:` lines of a `@go` block go into its `go.mod`. Errors map to `.v2` lines: `BuildError: block 'fast' failed to compile: <first error>`, `data = {diagnostics, output}`, ≤ 20 printed; warnings never. One in another file is at the body line that led there, and its message starts with its own place (`/usr/include/c++/16/bits/unique_ptr.h:1105:30: no matching function …`): for gcc and clang the `#include`, or the use of the template (`required from here`, `requested here`), the macro or the inline function; for zig its trace; for go the preamble's `#include`; for rustc the use of the macro, or the line with a path to the file or its crate. Of a failed link the message is the linker's first error, without its command line; a name that nothing has gets a hint on how to link its library (`linking`), a full disk one on what to empty (`room`).

### 15.8 Loading, binding and calling

A cached file cut short, emptied or zeroed, as a power cut can leave it (`cache::held` looks at its ELF headers; `execvp` would run an empty program as a script of `/bin/sh`), is evicted before it is used and built again. A damaged image or a missing `__v2*` symbol: evict, rebuild once; then `LibraryError: not found in the library of block 'fast' (path): __v2x_f`. On a file system mounted `noexec` nothing loads or runs (17.3), and the error says so (`cache::noexec`). Never unloaded. The Go library loads with SIGINT, SIGTERM, SIGHUP, SIGQUIT blocked.

### 15.9 Reverse calls (`host_call`)

Only from the calling thread during the call: `V2 can only be called from the thread that called into this library, while that call is running`. Unknown route: `'x' is not imported by this block`. `ConvertError: args_json must be a JSON array`. The result stays valid until the thread's next call; failure: NULL, `LAST_ERROR` = `Type: message`. One depth level. `fatal` prints the panic and ends the run with 1 (a copy that `parallel` made: 5.15).

## 16. Native FFI layer

`extern` calls libraries through libffi (`ffi/`). 64-bit only.

### 16.1 The `extern` statement

Bodies parse at once: errors are `SyntaxError`s (a body with a preprocessor line, `#include`, `#pragma` or another: at first reach, `LibraryError`s). First reach loads the library and every symbol the body declares (`LibraryError: not found in library 'm' (libm.so.6): cosf128, foo`; nothing bound), one `NativeFn` each, cached on the node. Binds names as `const`s, or `as ns` as a dict, with the constants (16.11) after the functions, which win. Not hoisted.

### 16.2 Library resolution

`"c"`: `libc.so.6`, `libc.so`. `"m"`: `libm.so.6`, `libm.so`, then `"c"`. With `/`: a path from the `.v2` folder. `*.so[.N]`: itself. Bare `N`: `libN.so`, `N.so`. The `.v2` folder first, its newest `libN.so.<digits>` too, but not for `"c"` and `"m"` (a hit stops the search even if its load fails), then `dlopen`, then the newest `libN.so.<digits>` in the system lib folders. `RTLD_NOW | RTLD_LOCAL`. Failure: `LibraryError: cannot load library 'sqlite3'`, one line per attempt, `hint: put the library next to the script or give its path`. Never unloaded.

### 16.3 The C declaration parser (`ffi/cdecl`)

Modes: a definition head, an `extern` body, a header. Calling conventions and attributes are ignored; unknown names only before `*`; typedef names such as `int32_t` and `size_t` are known everywhere, in C++ with `std::` too, and `time_t`, `off_t`, `pid_t`, `mode_t` and their like (`system_type`) outside a definition's head; the C++ library's four types (15.3) also without it after a `using`, and under a block's own name for one (`Tables.library`). `as_in_c` puts C++'s `using N = T;` and `class N {` the older way first. A C++ struct's member functions, constructors, static members and types are skipped; a private field refuses its value. A struct or enum that V2 can't follow is opaque: one with a layout attribute, a bitfield, a union or such a type as a field, under a `#pragma pack(n)` below its alignment, or, in an `extern`, with an `#if` or `#include` around some of its fields. A pointer to it can be taken; its value says why not (`Tables::refused`: `struct s is refused: 'packed' changes how the type is laid out, …`). Other mistakes are an `extern` body's errors, a missing `;` at the end of its line and a bracket never closed at the bracket (`P::cause`); a header's item with one is skipped. Messages (unit-tested): `unions are not supported in extern: pass a pointer to one, or wrap the function in a @c block`; `only functions can be declared in extern`; `unknown type 'SQLITE_API' — declare it with a typedef, or remove macros from copied declarations`; `type 'long double' is not supported`; `cannot read this declaration`.

### 16.4 `CType` and platform sizes

`Void`, `Bool`, `Int{size, signed}`, `F32`, `F64`, `Str` (`const char*`), `OwnedStr`, `Ptr`, `Struct`; `CTy` is the whole C type. LP64; plain `char` signed (x86-64). An `extern`'s parameter or result is text only as `const char*`; in memory (16.8: a field, an item, a callback's argument) `char*` is too.

### 16.5 Argument conversion (V2 → C)

`ArityError: cos() takes 1 argument (2 given)`; named: `ArityError: cos() takes positional arguments only`. A handle: `ConvertError: cannot pass a py handle (datetime.date) to native code; convert it with to_data(h) first`. Else `ConvertError: argument 2 ('exponent', double) of 'pow': <reason>`: `300 does not fit in uint8_t (0..255)`, `expected an int, got float` (a plain `char`, as a parameter, a field or an item, also takes a `str` of one ASCII character: `mem::int_for`), `string contains a NUL byte at index 5`, `null is not a string`, `got str — declare it const char* if the function only reads it; one that writes to it or frees it takes a native pointer`, `got bytes — declare it const unsigned char* if the function only reads it; one that writes to it takes a list` (`mem::not_const`). A str, or bytes for a pointer to `const` bytes (`CTy::reads_bytes`) or a slice of them, is a copy with a NUL after it that lives for the call only.

### 16.6 Return conversion and native pointers

`ConvertError: return value 18446744073709551615 of 'f' does not fit in a V2 int — declare the result as a signed 64-bit integer to get it as a negative number`; `ConvertError: the string 'f' returned is not valid UTF-8 (at byte 0)`. `Str` is never freed, `OwnedStr` freed by `__v2_free`, unless it stands in a loaded library (`in_a_library`: a literal, a static buffer, one of this thread's); NULL → `null`. A native pointer is a handle in `handles::NATIVE`, shown `<native sqlite3* 0x000001d2c3e4f5a0>`, equal by address, never freed; operations raise `TypeError: native pointers support no operations — pass them to extern functions`, on a `char*` `a char* is a pointer, not text — declare the function const char* to get a str` (`native_ops`).

### 16.7 The call path (`ffi/call.rs`)

The `Cif` is built once, a variadic function's at each call; compiled shims skip libffi. Lazy flush: `C_RUNTIME_DIRTY` and each library's `FlushTarget`; `flush_native()` first notes C stdout's unfinished line (`note_c_stdout_end`), then runs the due `__v2_flush`es, then `fflush(NULL)`. It runs before V2's writes, `input()`, children that inherit stdout, a call into another library than the last one (`switching_to`), the run's end, interrupts, and every 256th call. Steps: flush, depth +1 (64), convert, mark due, call (ints read as `u64`, narrowed), error slot and result, pending panic or exit, depth −1, `stop_if_interrupted`, the 256th call's flush, a callback's pending error (16.9), then the result is returned or the slot's error raised. No timeout, and a crash is caught only in a copy (5.15).

**Crashes** (`ffi/crash.rs`): SIGSEGV, SIGBUS, SIGFPE, SIGILL or SIGABRT in a native call prints an uncaught ForeignError, `foreign_type` the signal's name, at the function, as a Zig panic does (`crash::report`, 15.9); then the default action ends the process by that signal (as a container's first process, which none does, it exits with 128 + the signal). The innermost call (`crash::Call`) knows whose code runs (`Stage`): the function's, or V2's own as it reads or frees what the function gave it, which the message then says: an `abort()` there is the C library's, which found the heap damaged, unless V2 had no memory left (`alloc::NONE_LEFT`); V2 code that uses a typed pointer (16.8), or that loads a library, whose constructors run then (not Go's), is such a call without a function, at the line of the access or of the block. The handlers go in before the first library loads (`crash::watch`): a Go runtime, always later, keeps Go code's own crashes and hands on the others, the `abort()` it ends the process with after a fatal error of its own too (the report calls no `__v2_flush` of Go's: that runtime takes no call then), and a signal that something preloaded handles stays its. `watch` also closes the last 1/16 of the interpreter's stack (`mprotect`): a crash there is a stack that is used up, and no frame of up to 16 MB (4 or 1 MB with the smaller stacks, 5.9) jumps over it into another thread's. A handler of the native code's that calls V2's by the signal's number alone gets no reason (`sigaction` says which it is), and one that jumps out after the report goes on. They run on a stack of 256 KB with a closed page at its end. Where the heap is broken or a lock is held, the report may not come: when it crashes or panics itself (silently, `crash::reporting`), or 1 s after the crash (`alarm`; a timer of the native code's with the same signal doesn't end it), its first line, made without the heap, is written alone. What a callback raised, for which C got 0 (16.9), is the report's cause. For V2's own crashes (code that a callback runs, and running out of memory, too), on a thread that native code started or in a process that it forked, the action from before `watch` takes over.

### 16.8 Structs, lists for pointers, typed pointers (`ffi/mem.rs`)

C layouts (`StructDef::new`); `call::call_rich` holds a `mem::Keep`. A struct is a dict with exactly its fields, or `{}`: zeros (`write_struct`); a pointer takes a list or dict, copied back unless `const` (also one inside a struct that goes by value or to a `const` pointer), over the items that a list still has then (a callback may have changed it). What has the bytes it had before the call isn't (`Made::changed`): V2's value stays, or what a callback or another copy of the same list gave it, but an int in the place of a C float becomes one. A pointer to one of the call's copies reads as V2's own value (`Keep::own`), a str or bytes with what C wrote there in place. `{}` gets every field. 10.5's limits hold for them (`Keep::copy_in`). Outside a call: `V2 can't store a str through a pointer: its copy would outlive the call; store a native pointer`. Typed pointers: `p.f` and `p[i]` read and write memory, unchecked; `p[a:b]` is a list of what `p[i]` gives, `bytes` for an `unsigned char*`, a `char*` and a `void*` (`get_items`): `TypeError: a pointer has no end to count from: give both places from its start, as in p[0:n]`. A returned pointer (`call::pointer_result`): `null`, a typed pointer, the V2 function of a callback (16.9), else a native pointer.

### 16.9 Callbacks (`ffi/callback.rs`)

One leaked closure per function and signature (`MADE`). Its signature can't have a struct as the result, `...` or a C++ string (`callback_problem`). For a pointer it gives `null` or a native pointer (`give`): `a callback's result: C would keep a copy that is gone when the callback returns; return a native pointer, as from C's strdup`. Off-thread: `v2: a C library called a V2 callback from another thread, or while V2 wasn't calling it: …`, then abort. The first error is kept (`PENDING`), C gets 0, and it is raised after the call.

### 16.10 Variadic functions

`ArityError: printf() takes at least 1 argument (0 given)`. Extras convert by V2 type; else `ConvertError: argument 2 (...) of 'printf': expected an int, a float, a bool, a str, bytes, null or a native pointer, got list — declare the function in an extern of its own with this parameter written out`.

### 16.11 Headers (`ffi/header.rs`)

`SyntaxError: an extern with #include needs a name for the header's functions`. A `#` that starts no line of the C preprocessor is a `SyntaxError` too, with a name or without (`` C has no directive `#the` ``: `no_directive`), but not after an `#if`. `<cc> -E -dD -I <.v2 folder> <flags of [lang.c]> -w -x c -` with `LC_ALL=C`, cached in `~/.v2/cache/build/headers/<k>.i` (`k`: 32 hex of the sha256) while its files are unchanged. A function of the header that the library doesn't have is left out; the body's own declaration of a name wins. No compiler: `LibraryError: cannot read the headers without a C compiler: …`. Constants: `header::constants` finds the names that a `#define` gives a value (not C's own `__…` nor the compiler's); a second run, with `-P` for `-dD` and a line `"NAME" NAME` for each, writes them out. `P::values` works them out with C's integer types (`Num`: `~0U`, `1 << 31`, casts), floats, texts and numbers cast to a pointer (`null` for 0, else a native pointer); others are left out. The numbers are known before the body is read, for its arrays' sizes, but for one that the body gives another value (`#undef`). Enum names come from the parser's tables, an `extern` body's too; after a value V2 can't work out (`sizeof`), the names up to the next one with a value of its own are missing.

## 17. Custom engines

Users call engines languages (DOCS 5, 13): a custom engine is a "custom language", declared by a `[lang.<tag>]` table (18.2) or a `lang` statement (17.2). Its kind is the key that holds its command: `run` (`CustomKind::Run`, `engines/runonly.rs`, DOCS 13.1) runs a command on a temp file; `build` alone (`CustomKind::Build`, DOCS 13.4) builds each block into a program and runs that as `run` runs its command (17.3); `adapter` (`CustomKind::Bridged`) speaks VEP/1 through `engines/session`, as `py` does (DOCS 13.2). Custom tags use the Plain scan profile (3.8).

### 17.1 Specs and validation

One validator, `engines/spec::validate`, for a table and a statement's values (as TOML values: a V2 str, int, float, bool or list of them). The caller then rewrites the command's paths (18.1) against the project root, or the folder of the statement's file (`config::rewrite_command`).

| Key | Kinds | Rule | Default |
|---|---|---|---|
| `run` | run | a command; one word contains `{file}` | `run`, `build` or `adapter` |
| `build` | run, build | a command; words contain `{file}` and `{out}`; beside `run` checked and kept: a run uses `run`, `v2 build` compiles with `build` (23.6) | |
| `adapter` | adapter | a command; no word contains `{file}` | |
| `ext` | run, build | `[A-Za-z0-9_]+`, one leading `.` dropped | the tag |
| `startup_timeout` | adapter | seconds ≥ 0; 0 = none | 30 |
| `call_timeout` | all | the same | 0 |

A command is a list of non-empty strings, or a string `config::split_command` splits: whitespace separates words, `"…"` and `'…'` group what they hold as written (inside a word too: `--a="x y"` is `--a=x y`); no escapes, no expansion, no shell. Tags match `[a-z][a-z0-9_]{0,31}`; `v2`, `export`, `import` are reserved. Messages: `invalid language tag '{t}': a tag is a lowercase letter, then up to 31 lowercase letters, digits and _`; `'{t}' is reserved`; `'run' (a command with {file}), 'build' (a command with {file} and {out}) or 'adapter' (the command that starts an adapter) is required`; `give run or adapter, not both`; `give build with run or alone, not with adapter: an adapter runs the code itself`; `build must contain {file} (the block's source) and {out} (the program it makes)`; `'run' must be a string or a list of strings, got integer`; `'run' must be a non-empty command, without empty words`; `'run': a ' isn't closed`; `run must contain {file}`; `adapter can't contain {file}: the adapter gets the code over the protocol`; `'ext' must be letters, digits and _, got "p.l"`; `'ext' only applies to a run or build command`; `'startup_timeout' only applies to an adapter`; `'{k}' must be a non-negative number of seconds, got -1`.

### 17.2 Registration

A table named after a built-in tag configures it (18.2). `lang NAME { key: value, … }` (4.1, `StmtKind::Lang`) is a statement: the parser checks its keys (SyntaxErrors: `unknown key 'rnu' in lang r` with a did-you-mean, else the list of keys, or for `kind`/`command` a hint naming `run:`/`adapter:`; `'run' is given twice in lang r`; `lang r takes run: or adapter:, not both`; `lang r takes build: with run: or alone, not with adapter: (an adapter runs the code itself)`; `lang r needs run: (a command with {file}), build: (a command with {file} and {out}) or adapter: (the command that starts an adapter)`). When it runs, the walker evaluates the values in source order (the VM leaves a body holding one to the walker) and `builtins::declare_lang` validates them as a table, its errors `ValueError`s prefixed `lang: ` at the statement: a value no table holds (`'run' can't be null`), 17.1's, `lang: 'py' is a built-in language — configure it in [lang.py] in v2.toml` and `lang: language 'r' is already declared (main.v2:3)`. It starts nothing. `define_engine` and `engine_available` (the old names) are NameErrors whose message names `lang` and `has_lang` (`interp::name_habit`).

### 17.3 Run engines

1. Source: the processed body, `\n` endings, UTF-8.
2. Written create-new, 0600, to `<run>/run/{tag}-{n}.{ext}`; `{file}` becomes its absolute path.
3. Spawned under 8.3 after flushing output: stdin V2's, inherited, or where V2 holds some of it (5.10) a pipe that a thread fills with that and what comes after it (`stdin::Relay`), and what the program left in it comes next for V2 (what it read ahead into buffers of its own is gone, from a file too unless it puts the position back as it ends, as C's stdio does); stdout inherited (statement) or piped (expression); stderr streamed, its end kept: 64 KB to look for 15.5's line in, of which `data` gets the last 4096 bytes. Spawn failure: LangNotFoundError `could not start '{path}': {os error}`; of a program that V2 built (`cache::built`), IOError, for a `noexec` folder `cannot run {block}: V2's cache folder {path} doesn't let programs run (its file system is mounted noexec): set HOME to a folder that does`, or without a home folder `the temp folder {path} …: set TMPDIR to a folder that does`.
4. `call_timeout` kills the tree: TimeoutError `@{tag} block ran longer than call_timeout ({n}s) and was stopped`.
5. Wait, kill the tree, reap; delete the file.
6. Non-zero: ExitError `@{tag} block exited with status {code}` or `@{tag} block was killed by signal {n} ({SIGNAME})`, `data = {status, signal, stderr}`. Else a statement gives `null`, an expression its output minus one trailing newline. An expression's output past 1 GiB stops the tree: IOError `@{tag} block wrote more than 1 GiB of output: …`.

A `build` language (`build` without `run`, `build::built_custom`) replaces steps 1-2, and 5 has no file to delete: the body is built once per run (memoized as 15.1's), in 15.6's cache under the key of `{engine: tag, mode: "build", command, flags: [ext], source}`, into `prog`: on a miss, a temp build folder is the cwd, `{file}` becomes `block.{ext}` and `{out}` `prog`, the output is captured (to `build.log`), and only `prog` and `build.log` stay. The program then runs as steps 3-6 with no args but 17.4's variables. `command[0]` must resolve (cache hit or not). A failed command, or one that made no executable `prog`: BuildError `@{tag} block at {file}:{line} failed to compile: {reason}`, `data = {output}` (at most 64 KiB, with `block.{ext}:N[:C]` as the `.v2` place), and uncaught it prints up to 20 other lines. How the reason and the error's place are chosen: `custom_build_error`.

### 17.4 Block args as environment variables

Inherited environment minus every `V2_ARG_*`, plus `V2_ARG_<name>` per arg: a `str` as is, others as compact JSON. Errors: ValueError `block arg '{name}' can't be used as an environment variable name`; ConvertError `block arg '{name}': a {type} can't be passed to a run language`, `block arg '{name}': NaN and infinity have no JSON form`, `block arg '{name}' contains a NUL character`.

### 17.5 Bridged engines

One worker per tag per run, started lazily, VEP on stdin/stdout, cwd and environment inherited. The handshake: 8.4, 9.3. Blocks read standard input only through `init`'s `stdin`, as fd 0 is the protocol's. The adapter documents its block value and what `@export *` takes.

| Cap | Without it, the host raises |
|---|---|
| `modules` | ImportError `language '{tag}' cannot import packages` |
| `handles` | nothing sent; an `h` tag is a ProtocolError |
| `kwargs` | ArityError `{tag} functions take positional arguments only (got '{kw}')` |
| `reverse` | ImportError `@import inside @{tag} blocks needs the 'reverse' capability` for an entry that has only a route (13.7); ConvertError `language '{tag}' can't receive V2 functions (no 'reverse' capability)` |

### 17.6 Adapter checklist

Handle `hello` (first), `init`, `load`, `call`, `ret`/`err`, `out`, `bye`; answer an unknown `t` with `err` ProtocolError; one JSON frame per line, ≤ 64 MiB (9.1); keep user stdin and stdout off the protocol, and give back the input that no code has read (9.9); one reply per request, innermost first; catch every exception; values per ch. 10; exit quietly at EOF. `module` needs `modules`; `op` and `release` (`h`) need `handles`; reverse `call` and `release` (`fn`) need `reverse`.

Conformance kit: `cargo run --example vep_check -- KIT.json -- COMMAND [ARG …]`. KIT.json holds snippets in the adapter's language (its header lists them); `handles` and `kwargs` aren't checked yet. Exit status: the failure count. `run.rs` runs it on the fake adapter, py.py and lua.lua.

## 18. Configuration

`config/`; loaded before any parse, on the main thread (1.3); a built program with blocks loads it on the interpreter's (23.6).

### 18.1 Files, project root and relative paths

The project's `v2.toml` is the only file. `~` is `$HOME` (`config::home_dir()`, absolute); V2 writes only `cache/` in `~/.v2`; `install.sh` puts `v2` in its `bin/`. Root: from the entry file's real folder (doctor: the cwd) up to the first regular `v2.toml` that the user (`config::user_id`, debug: `V2_TEST_UID`) or root owns, the file and a link to it both (`find_root`); others' go in `Config.skipped`, a doctor note. Relative paths resolve from `v2.toml`'s folder (`V2_LANG_*`: the cwd).

### 18.2 Schema

`[lang.T] program` (a command, 17.1: the whole argv with `{file}` for ruby, java, cs; no `{file}` for a worker), `flags` (c, cpp, rust, zig, go; an array), `startup_timeout` (30; py, js, lua, adapter), `call_timeout` (0); `run`, `build` or `adapter`, `ext` (custom, 17.1); `[python] venv`; above the sections `recursion_limit` (a whole number from 1 to 1,000,000; 10,000; 5.9), which a built program has from its build (23.1). Errors: `[lang.ruby]: program must contain {file}`; `[lang.ts]: ts runs on the js language; configure [lang.js]`; `[lang.node] names a program, not a language: …`; `built-in language 'py' can't take 'run': name its program with program = …`. The old names: `[engines.py] is [lang.py] now: rename the section`; `[lang.py] command is program now: rename the key`; a custom table with `kind` or `command`: `[lang.r]: a custom language's command is run = "…" (with {file}) or adapter = "…" now, in place of kind and command`.

### 18.3 Layers and merging

Defaults < `v2.toml` < `V2_LANG_<TAG>`. Both `[python] venv` and `[lang.py] program`: `[python] venv and [lang.py] program both choose the Python: …`.

### 18.4 Environment overrides

`V2_LANG_<X>`: one path, upper-case name. It replaces a built-in bridged or compiled engine's whole `program`, else its first word. A `V2_ENGINE_<X>` (the old name) with a value is a config error, `V2_ENGINE_PY is V2_LANG_PY now: rename the variable`: ignored, it would run another program than the one it names.

### 18.5 Parsing and validation

Errors exit 2: `<path>:12:5: config error: <toml message>`; `<path>: config error: [lang.py] startup_timeout: expected a non-negative number, got string "30s"`; `unknown key [lang.py] progam (did you mean 'program'?)`. A key in another table than its own is told where it goes, when that is one table: `unknown key [lang.py] venv (it goes in the [python] section)`, `unknown key [python] program (it goes in the [lang.py] section)`, `unknown section [js] (did you mean [lang.js]?)`, `unknown key [lang.perl] program (a custom language takes run, build or adapter instead)`, `unknown key [lang.py] recursion_limit (it goes at the top of the file, above the first [section])`. A tag that is like a language's (`[lang.r]`) is taken for a misspelling (18.2) only without a key that is, or is like, one of a custom language's own: `unknown key [lang.r] rnu (did you mean 'run'?)`.

## 19. CLI, doctor and check

### 19.1 Commands and exit codes

`v2 FILE [ARGS...]`, `check`, `doctor`, `cache clean`, `build`, `--version`, `--help`. Exits: 0 success; n `exit(n)`; 1 uncaught error; 2 usage or config error; 3 uncaught LangNotFoundError; an interrupt ends v2 by its signal (6.5; a shell shows 130 for Ctrl+C, 143 for `kill`), else 130; 141 closed stdout or stderr; 101 internal panic.

### 19.2 v2 doctor

Probes engines anew; prints `LANGUAGE STATUS VERSION FROM COMMAND`, `notes:`, `config file:`, the version, `ready:`, `not ready:`. Exit 0.

### 19.3 v2 check

Parses FILE and its imports, reports SyntaxErrors, `import`s of `.v2` files that can't work (missing, circular) and undeclared names, runs nothing: `check main.v2: 2 files, 0 errors`. Exit 1 on errors.

### 19.4 v2 cache clean

Deletes what is in `~/.v2/cache/` and lists what it can't; exit 0 either way (2: no home).

### 19.5 v2 build

`v2 build [--pack[=TAGS]] FILE [-- ARGS...]`: ch. 23, `--pack` 23.7. ARGS without `--pack`, no TAGS after `=`, a tag the script doesn't use or `v2 build` compiles: exit 2. A trial run that fails, or never starts a named tag: exit 1. No C compiler: exit 3. A compiler out of memory or disk space, or without a part of itself or the C library's headers (its own words say so): a line for each, exit 1. Any other refusal: `v2: internal error: the C compiler refused the generated code`, exit 101. An import that will fail in the program (no file, one that doesn't parse, or the program itself) gets a line on stderr; the exit code stays 0.

## 20. Security model

### 20.1 Trust boundary

Same-user tool, no sandbox. Data never becomes code; no code the user didn't choose runs through the cwd, a relative `PATH` entry or the caches (20.2).

### 20.2 Threats and mitigations

Temp files are private and created new (`v2 build`'s staged program too: `put_in_place`); adapters come from the binary; programs and libraries are found only where documented. `~/.v2/cache/*` folders are owner-only (`config::private_dir`) and a cached program runs only if the user owns it; another user's `v2.toml` is skipped (18.1). Text from data is escaped in the error report (2.4), and a missed key's suggestion costs its length (5.9).

### 20.3 The private run directory

`<run>` = `v2-{pid}-{32 hex}` in `TMPDIR`'s folder (made absolute, also for the programs that V2 starts in another folder), or in `/tmp` when it is unset or empty; mode 0700, owner-checked. The adapters and run blocks written into it have their modes set too (folder 0700, file 0600), whatever the umask (`rundir::write_new`). Error: `cannot create a private temp folder in {base}`. V2 removes it at every exit that it makes itself (6.5). `parallel` fixes its path before it forks (`rundir::fix`): the copies and the run have the one that the first of them to need it makes, and the run removes it. One left by a hard kill, a native crash, a library's `exit()` or running out of memory (21.2) is removed by the next run that makes its own, once it is 5 s old (`MARGIN`).

## 21. Failure-mode matrix

### 21.1 Conventions

Rows: failures with effects past the error raised; static SyntaxErrors aren't listed. Dead: 8.2.

### 21.2 Matrix

| Trigger | Kind | § | State after |
|---|---|---|---|
| **Setup** |
| No usable toolchain or configured command | LangNotFoundError | 7.6 | memoized; no fallback; exit 3 |
| Worker can't start or is too old | LangNotFoundError | 8.4 | Dead (SpawnFailed) |
| No `hello` in `startup_timeout` | TimeoutError | 8.4 | killed; Dead |
| Exit before `hello`; `init` answered `err` | LangCrashError | 8.4 | Dead |
| Not `hello` first; `vep` ≠ 1 | ProtocolError | 9.3 | killed; Dead |
| Invalid config | config error | 18.5 | exit 2 |
| **Blocks and imports** |
| Exception in a block | ForeignError | 9.6 | definition `Failed`; action kept nothing |
| `@export` names an undefined name | ImportError | 12.2, 15.2 | `Failed` |
| Module selector without `modules` | ImportError | 13.5 | nothing sent |
| Waiting block or `import` fails | its error | 12.7 | block `Failed`; `import` retries |
| Inner `@import` before its block loads | ImportError | 13.7 | next call looks again |
| **Calls and values** |
| Foreign exception, `sys.exit()`, `process.exit()` | ForeignError | 9.6 | worker runs on |
| Named args where none are taken | ArityError | 5.7, 17.5 | nothing sent |
| Callback into V2 while idle or off-thread | Error | 9.8 | not run; stays valid |
| Worker dies | LangCrashError | 8.6 | Dead |
| Use of a Dead session | LangCrashError, after SpawnFailed its LangNotFoundError | 8.2 | Dead |
| Bridged call over `call_timeout` | TimeoutError | 8.5 | killed; Dead |
| Bad or oversize frame, out-of-order reply | ProtocolError | 9.11 | killed; Dead |
| Output below the language level | none | 9.9 | on stderr |
| Panic or exception in an export | ForeignError (a Zig panic ends the run with 1: 15.9) | 15.4 | library stays |
| Native crash, `abort()` | ForeignError, caught only around `parallel` (5.15) | 16.7 | ended by the signal; run dir left |
| Native `exit()` | none | 16.7 | process gone; run dir left |
| Run engine or program exits non-zero | ExitError | 17.3 | `data.stderr` tail |
| Run engine or program over `call_timeout` | TimeoutError | 17.3 | tree killed |
| **Build** |
| Compiler error; unexportable function | BuildError | 15.7 | not cached; memoized |
| Library fails to load or lacks symbols | LibraryError | 15.8 | cached: rebuilt once |
| A script's program fails to build | none | 23.5 | `.failed`; the script runs |
| A script's file changes before its build | none | 23.5 | nothing built (exit 4) |
| A script's program can't be `exec`ed | none | 23.5 | the script runs |
| **FFI** |
| `extern` library or symbol missing | LibraryError | 16.2 | nothing bound |
| Result > `i64::MAX`; bad UTF-8 | ConvertError | 16.6 | owned string freed |
| **Host** |
| Circular `import` | ImportError | 6.4 | no module runs twice |
| Missing module file | ImportError | 6.4 | retried later |
| stdout's or stderr's reader gone | none | 6.5 | exit 141 |
| Failed `print` write | IOError | 5.10 | final flush: 0 → 1 |
| Script path not UTF-8 | usage error | 3.1 | exit 2 |
| Interpreter thread can't start | `v2: cannot start the interpreter thread: <reason>` | 1.3 | exit 1 |
| Failed write of worker output | IOError | 9.9 | worker runs on |
| Host out of memory | abort | 20.3 | run dir stays |
| Failed write of a diagnostic | none | 6.5 | exit unchanged |
| SIGINT, SIGTERM, SIGHUP, SIGQUIT | none | 6.5 | trees killed; V2 ends by the signal; no `finally` |
| `exit(code)` | none | 6.5 | no `finally`; `bye`, kill after 1 s |
| Host panic | none | 6.5 | children killed; exit 101 |
| `parallel` can't fork | Error if no copy | 5.15 | fewer copies |
| A `parallel` copy is killed, or hits a host panic | Error | 5.15 | others stopped |
| Native code crashes in a `parallel` copy | ForeignError | 5.15 | the item's error |
| `f` returns non-data, nests past 1,000 | TypeError, ValueError | 5.15 | names the item |
| A block that runs, or a `@go` one, in a `parallel` copy | Error | 5.15 | workers untouched |

## 22. Testing and conformance

### 22.1 Layout

`tests/run.rs` (harness, CLI tests); `tests/{host, engines, cross, imports, sweep, docs, install, compiled, ffi, custom, build}`; `tests/tools/{fake_adapter, vep_check}.rs`; `examples/` (V2 programs, each with its output at its end). The `.out` files in `sweep` are written from DOCS.md, never copied from what `v2` prints.

### 22.2 The `.v2` harness

Each `tests/**/*.v2` outside `fixtures/` runs as `v2 <file>` in its folder; headers `requires`, `exit`, `stderr`, `args`, `timeout`, `stdin`, `built` (why the output differs built: `V2_TEST_BUILD` skips the test, 23.6); stdout must equal `<name>.out`, and is empty without one. With a `<name>.in` it runs twice, its stdin a pipe and the file (`stdin: file`: only that). Fresh `HOME`. A test whose language is missing is a SKIP, or a failure when `V2_TEST_REQUIRE=py,js` names that language; `V2_TEST_ONLY=text` runs the tests whose path holds the text. As many run at once as there are cores; one that meets its time limit so runs once more by itself, and that counts. Debug-only `V2_TEST_` switches: `PANIC`, `NO_VM`, `NO_JIT`, `JIT_ALL`, `PANIC_STEP`, `PANIC_COPY`, `NO_TYPED`, `MAX_READ`, `EXEC_PAUSE`, `UID`, `VM_WHY`, `VM_DUMP`, `BUILD_OUT`, `BUILD_KEEP`. `V2_TEST_BUILD`, `V2_TEST_BUILT_RUN`: 23.4.

### 22.3 Rust unit and protocol tests

`#[cfg(test)]` per module; process and session tests re-run the test binary as the child (`V2_HELPER`, `V2_WORKER`); timer tests hold `engines::process::tests::serial()`.

### 22.4 Mandatory regression list

IDs are in the tests' comments (not R13, R28, R68, R69).
- R01 `cr_args`: `\r`, `\r\n`, U+2028 round-trip; replies stay in step.
- R02 `float_kind`: py keeps `1.0` a float; js makes it `1`.
- R03 `nonfinite`: NaN and ±inf round-trip.
- R04 `nonstr_keys`: non-string py keys → a handle; `to_data` key rules.
- R05 `decorators`: `@decorator` lines reach Python; `@@` unescapes.
- R06 `braces`: braces in strings don't end a block.
- R07 `unterminated`: `SyntaxError: @py block is never closed`, exit 1.
- R08 `def_in_loop`: a definition block loads once.
- R09 `try_locals`: locals survive caught throws.
- R10 `kwargs`: py gets keywords; js raises ArityError.
- R11 `async`: Promises and coroutines are awaited.
- R12 `js/packages`: Node packages import; a missing one is ImportError.
- R13 `docs/17.1-1`: DOCS 17.1 prints `22`, `20`, `44`, `47`.
- R14 `py/callbacks`: V2 callbacks; errors cross Python.
- R15 `datetime`: a py handle's attributes, methods, errors.
- R16 `trace_lines`: `e.line` and frames point at `.v2` lines.
- R17 `cross/order`: output keeps program order across languages.
- R18 `crash`: `os._exit(3)` → LangCrashError.
- R19 `timeout`: `call_timeout` stops a call in under 5 s.
- R20 run.rs: a cached C block needs no compiler; a damaged one is rebuilt.
- R21 `rust/panic`: a panic is ForeignError `panic`.
- R22 `cpp/exception`: C++ exceptions map to ForeignError.
- R23 `libc_libm`: `cos`, `pow`, `strlen` through `extern`.
- R24 `ffi/marshal`: range, NUL and `UINT64_MAX` ConvertErrors.
- R25 run.rs: a missing library lists 16.2's attempts.
- R26 `ambiguity`: two `mean` exports → DOCS 6.3's error.
- R27 `aliases`: `@python` and `@py` share a process.
- R28 `dup_label`: a duplicate label is a SyntaxError.
- R29 `bigint`: `2**60` through js.
- R30 `proto_key`: a `__proto__` key stays data.
- R31 `surrogates`: lone surrogates, no panic.
- R32 `stdin_turns`: `input()` and blocks each take what comes next of stdin.
- R33 `idle_timer`: a timer calling V2 gets 9.8's Error.
- R34 `subprocess`: a child's stdout goes to stderr.
- R35 `custom/run`: run engine output, `V2_ARG_*`, ExitError.
- R37 `custom/bridged`: the fake adapter works (modes `ok`, `noise`); each other mode gives its ch. 21 row.
- R38 `depth`: depth 64 works; 65 is RecursionError.
- R39 `bom_crlf`: BOM and CRLF files run.
- R40 run.rs: SIGINT or SIGTERM in a `@py` block → V2 ends by the signal, cleaned up.
- R42 `ts/strip`: typed `@ts` exports.
- R43 `export_star`: what `@export *` takes.
- R44 `module_names`: an invalid module name is ImportError.
- R45 `optchain`: `?.` short-circuits.
- R46 `def_fail`: a failed definition block stays failed.
- R47 `tree_kill`: a run block's children die with it.
- R48 `exit_codes`: exits 7, 1, 2, 3.
- R49 `import_syntax`: a module's syntax errors → ImportError.
- R50 `docs/8.3-1`, `reverse_*`: reverse calls, `v2_last_error()`, `exit(4)`.
- R51 `build_error`: BuildError at the `.v2` line.
- R52 `inner_lazy`: `block 'b' has not run yet — 'f' can't be called before it loads`.
- R53 `mapping_iter`: `for` over handles.
- R54 `constructors`: js classes called with `new`.
- R55 `ambiguity_order`: ambiguity counts blocks that haven't run too, but `*` ones only once they have.
- R56 run.rs: C blocks find files beside the script and `v2.toml`.
- R57 `signatures`: exports behind attributes.
- R58 `shells`, run.rs doctor: `@sh` is UnknownLangError; doctor lists run engines.
- R59 `define_engine`: run-time engines (the `lang` statement).
- R60 `lazy/unused`: a missing Node fails only at a js call.
- R61 `line_order`: waiting blocks keep source order.
- R62 `as_today`: a waiting import acts at its statement.
- R63 `lazy/files`: order across modules and languages.
- R64 `lazy/failures`: failures and depth in the waiting line.
- R66 `scopes`: reads before a local `let` see the outer name.
- R68 `engines/lua`: the Lua engine.
- R69 `parallel`: results, errors, Ctrl+C.

### 22.5 CI matrix

`ci.yml`: ubuntu-latest (Python 3.13, Node 22, stable tools) and ubuntu-22.04 at the minimums (Python 3.10, Node 22.13, Rust 1.56, Zig 0.14.1, Go 1.21.x), `V2_TEST_REQUIRE=py,js,ts,lua,c,cpp,rust,zig,go`.

### 22.6 Release builds and the install check

`release.yml` builds `x86_64-unknown-linux-gnu` on ubuntu-22.04 (glibc 2.35), runs `smoke.sh` and `paths.sh`, and makes a draft. The tag must be `v` + the crate version, and `install.sh` must name it, else nothing is built.

## 23. Built programs (`v2 build`)

The script and its V2 imports compiled to C and built with the C runtime `v2rt` into one executable. It does what `v2 FILE` does; 23.4 compares them. A program with blocks is that code as a shared object inside a copy of `v2` (23.6).

### 23.1 What builds

Plain V2, blocks of every language, `import`s from blocks and packages, `extern`, `has_lang` and `lang` (23.6). Not: a `lang` statement with a value that isn't a literal (`carried::literal`: null, bool, number, string without `${}`, list of those), and a second `lang` statement for a tag when one of the two has `build` (which one runs decides the build): `FILE:LINE:COL: v2 build can't build <what>: run the script with v2 FILE`, exit 1. A block that doesn't compile, or an `extern`'s headers that can't be read, stop the build with the error a run raises there, printed as uncaught (exit 1); a `build:` beside `run:` whose paths 18.1 can't rewrite, with that configuration error (exit 2). A compiled or `build:` language whose toolchain isn't found doesn't stop it (`lang/<id>`, 23.6). Without all of these: no `v2.toml`, no workers. The recursion limit is that of the `v2.toml` of the build (`Program.max_calls`), also in a program with blocks, which reads one for the rest (23.6). `script_dir()` is the executable's folder, in an imported file plus where that file was from the script.

### 23.2 The compiler

`build/program.rs` follows the walker, not the bytecode: a C function per function body, top level and module; frames, binding and `Flow` as the walker's, but a scope has no frame when no function made in it or in a scope inside it uses a name of these scopes, and nothing there imports or holds a block: its names are C variables (`sealed`, `unseen_body`), and a function made there counts only the scopes that are frames (`Fun.outer`). A `finally` is compiled once, and the value of a `return` on its way through it waits in that finally's own temporary: another `return` in there may be cancelled. Top levels split into ~16 KB functions; C past 256 KB into files per core. `-ffp-contract=off`: a run rounds `a * b - c` twice, and a C compiler may do it in one step. `-fno-builtin-pow`: nor may it put `1 / x` for `pow(x, -1.0)`, whose last bit can be another. Typed code (`build/typed.rs`): `tw<k>`/`tr<k>` on plain numbers, entered after tag checks, bailing (`goto bail`) wherever the general code would raise (a `throw`, a branch that ends in one and `assert` are bails too, so an error check costs its test); a function bails straight to the entry (`v2t_leave`, `__builtin_longjmp`: no call holds anything), so a call checks nothing after it and the C compiler can put it in line; `V2_TEST_NO_TYPED` turns it off. A call of a `func` whose name the program never assigns to goes straight to its C (`call_known`), when neither has a `...`, and the call is right and leaves out only parameters whose default is a literal; a function's own defaults run before the `func`s of its body are there, so a call in one of them doesn't (`Index.early`); debug builds check that the name holds that function (`v2_known`). The arguments of a function without a frame stay the caller's, in its temporaries: the function reads and assigns to its parameters there (`a[k]`; a function with a loop copies those it never assigns to, `A[k]`, without counting them), and the caller lets go of them after the call. So a surely declared name whose value nothing can change during the call is lent to a parameter the function never assigns to (`Index.changed`), with no count (`lent`; debug builds check it is still the same value after the call: `v2_lent`), and `map`, `filter` and `sort` lend their items so (`V2Fn.keeps`). Any other call goes through `v2_call`: arguments by name, and left-out ones with a literal default, are put in place by `call_placed` (`call.c`) for a function that makes no frame; the rest, and a wrong call, goes to the binder, which has the errors' texts. A function that ends lets go of its own names only, as all else is gone by then (debug builds check: `v2_ended`); one that fails, of whatever it has.

What a name, an item, a field, a parameter or a result can be is proved first, for the whole program at once (`build/typed/infer.rs`): every way a value gets somewhere adds what it may be to that place, over and over until nothing is added: its kinds, and which of the program's lists, dicts and functions. A list or dict is known by the expression that makes it (those that one literal holds in the same place are one): its items are one place (a cell), a dict's written-out keys one each and all others one (a shape). Of what only literals make, its length is proved too, when no `push`, `insert` or `pop` may reach it, and where its literals' keys are, when no `remove` may (`Plan::lengths`, `Plan::entry`). Lists that one place of the program may have, or one of which gets another's items (`+`, a slice, `filter`), are of a class (`Walk::alike`). Where only ints, only floats or only bools can get into the lists of a class, and none of them goes to code the proof doesn't know, they keep their items as C's numbers (23.3), and the program's code reads and writes them so with no look (`Walk::forms`, `Plan::form`, `Place::number`). Not a rest parameter's list, nor one that no expression gets first (those of `xs.map(range)`), nor one that a loop goes over, or an index reads or sets, where there may also be another kind of value than a list or null, or the index may be no int: the code for any value would look at the form at each item (`Walk::loose`). What a call by name gives as values is put together after it (`Plan::packs`, `v2_pack`); `range`, `map` and a dict's `values` make numbers at once (`v2_range_ints`, `v2_map_nums`, `v2_values_nums`). Whatever goes to a block, a library or a builtin the proof has no rule for, and whatever comes from there, may be anything, as may all that is in it, and a function given to them may be called with anything (so with an operator on what may be a Python or Lua object, in a program that has such code: `asks`); a value that may come from there or from the program keeps what the program's own may be beside it. A method it has no rule for never gives a value, so a new method needs one; debug builds check every claim as the program runs (`v2_sure`, `v2_fixed`), and `tests/host/values/every_way_in` and `tests/compiled/c/ways_in` go through the ways in. `build/program/known.rs` leaves out the tests of what is proved: a name kept in a C variable that can only hold one kind of number is a C number (`At::Number`; its `V` is written where one is needed), arithmetic and comparisons of such are C's own, with tests for an overflow and a zero, and an item or member of what can only be a list or a dict (or null) is read and written where it is (`v2_li`, `v2_ds`, `v2_dt`), with no look when that place is proved (`V2_ITEM`, `V2_FIELD`: in the object's own block when it has few enough). What can only be plain, or a list of plain values, or a dict of them that keeps the keys its literals write and gets no others, is let go of with no look into it (`Held::Flat`, `v2_free_flat`; debug builds look). `build/program/calls.rs` does so for calls: one of a builtin, or of a method of what can only be one kind of value (a dict's, when it can't hold a function under that name), goes straight to the C function with its arguments lent, and `len`, `push`, `pop()`, `get` and the builtins of numbers are done in place. `build/program/texts.rs` does so for strings: an f-string is made at once (`v2_join`), when each piece in its turn has become the digits of an int, a string where it is, or the text of any other value; `s[i]` and `x += y` of two strings are done in place, as is a `for` over a string (`Gen::for_loop`). A list or an item stays borrowed while the values after it are worked out if those run no code of the program and change nothing (`Gen::still`): a builtin, or a method of a list or a dict, counts as such only when `quiet` names it; every method of a string or bytes does. It is a proof, not a guess, so there is one version of each and no way back out of it.

A value that something else holds is used where it is, with no copy and no count, as long as that can't lose it (`build/program/lent.rs`): a name declared with another name, an item or a member (`Held::Lent`: `b<k>`, not a place in `L`), the names of a loop, and an argument that is an item or a member. `build/typed/infer/holds.rs` proves it. It numbers, in the order of the text, each place where a cell may lose what it holds (an assignment, `pop`, `remove`) or where what it is of may move its items (`push`, `insert`, `sort`, `reverse`, a key the dict may not have yet), and each call of the program's own functions. The methods are known by name (`Look::called`): a new one that does either has to be added there, or what is lent is used after it is gone. A value stays where it is while no loss, for any cell on the way to it, comes before the end of what uses it (the name's block, the loop's body, the call), and no call there gets to one; for an argument, which is lent by its place, no move either; a function that code outside the proof was given may be called at any time. A loop over a list or a dict that nothing in its body changes goes over it in place; one over a list that may change in it goes over its own copy in the same way (`Gen::over`). A lent name's slot in `L`, where names are looked up when the program runs, only says that it is declared. Debug builds count these values all the same, in that slot (marked `V2_LENT`) or a temporary, and abort when nothing else holds one at the end (`v2_rel_lent`) or an argument's place holds something else after the call (`v2_lent`); they overwrite each small block they free and what a list or dict grew out of. `tests/host/values/borrowed` takes the value away in every way there is. A name that always has a string, bytes, a list or a dict, one of these, also has that object in a C variable of its own (`object_var`): nothing else can get at it, so C doesn't read the name and the object again after each store to an item. Every write of the name renews it (`has_value`; debug builds check: `v2_has_object`).

### 23.3 The runtime (`v2rt`)

C11, libc only, `src/build/v2rt/`, message for message with the Rust runtime (`json.c` takes and refuses what serde_json does, in the words of `serde_error`; `parallel.c` forks). It is compiled once for a C compiler and its flags; `~/.v2/cache/build/rt-<key>` keeps the objects. Each function and table is in a section of its own, and the link leaves out what nothing in the program reaches (`--gc-sections`): the program's table has no function for a builtin or a method whose name is in none of its sources (`Gen::row`). `unicode_tables.h` has the mappings of case as runs of characters with one difference (`CaseRun`). Objects, lists' items and dicts' entries up to 288 bytes come from lists of freed ones, one for each 16 bytes of size. A list made with up to 15 items has them in its own block, and a dict up to 10 entries, until it grows (`OWN_ITEMS`, `Dict.own`). A list's head has its form (`Obj.form`): 0 for items that are values, of 16 bytes each; else they are all ints, all floats or all bools, one after another in 8 bytes or 1 each (`V2_NUMS`, `v2_width`), up to 30 or 240 of them in its own block. The runtime looks there wherever it takes a list: once for each item (`v2_it`, `v2_put_it`), or once for the list, with a loop for each form (`V2_BY_FORM`), where a look at each item was measured to cost time. `v2_room`, `v2_list_add` and `v2_list_push` are only for lists of values, `v2_list_more` is for all; what sets an item, and what gives the place of one as a `V *`, never gets a list of numbers. Debug builds turn the address of numbers by 2^62 (`V2_OFF`), where code that forgets to look faults, and check what goes in (`v2_fits`). What gets free while something is being freed waits in a list linked through the counts (`dead`). A literal's values go straight to their places, the numbers it begins with worked out before it is made (`Gen::made`; a dict's need no lookups when its keys are plain, each once), and one that fits is taken from those lists in the program's own code (`v2_few`); one of more than 16 values (`weigh`: a list or dict counts as one itself) that are all written out is data, which `v2_like` copies, as is each such part of one of more than 64: C that stores thousands of values takes gcc minutes, for which the program's strings are one array too (`S[]`). A string or bytes written in the program counts no use, only its end (`V2_IMMORTAL`). A one-character ASCII string is one shared object, which counts none (`v2_ascii`). The bytes of a new string of up to 32, and of an f-string's pieces of up to 32 each, are looked at as they are copied (`v2_bytes`): if all are ASCII its characters are counted then (`v2_counted`), else when first asked for. The methods go through a string eight bytes at a time (`by_words`, `next_hit`, `next_space`, `next_break`), and where nothing changes in it give the string itself, unless it has room to grow (`itself`). A dict's hash is seeded at start as the interpreter's; its index keeps 32 bits of each key's hash, and so does each string that a dict was asked for, until it grows (`Obj.at`; in one of 240 bytes or more made while the program runs, `at` is its size: `LONG_KEY`). The dicts that `from_json` makes share their keys of up to 32 bytes: the program's own strings, and those met first (`v2_key`). What a name, member or item holds is found as a `V *` (`Gen::spot`: `v2_slot`, `v2_item`), and each place of the program that looks a key up tries first where it last was (`KA`). Reads, truth, arithmetic and comparisons (`num_code`: numbers as ints, then as doubles; `same_code`: other values, a character of an ASCII string as its byte; `in_code`: `in`, a list of literals without making it) and `op=` on a number use it there, with no reference taken. `x op= value` is done where x is (`onto_code`: numbers, and a string added to a string); what x held is read before the value only where the value can change it (not `Plan::steady`, which goes by every slot an assignment may reach, by name too: `Index::assign`). A name that its own function has surely declared where it is used (`Index.sure`: the declaration comes before the use, with no function made between) is read and written with no look at whether it is declared (5.6) or a constant; a C function whose names in `L` are all used so marks none of its slots empty (`Fun.empties`). A literal, a number computed in C and a value read where it is go straight to the name or the result they are for (`Gen::fill`). In a condition `&&`, `||` and `!` are jumps (`Gen::branch`). An assignment to an item or a member takes no reference to what has it either, when its value can't run a function (`Gen::still`). Where a test fails, the general code runs from the start, as nothing has happened yet. In a program that carries the runtime a list or dict is printed from a copy, as another language's object in it may run code that changes it (5.11's borrow rule). A method is found by its place in its kind's table, which the compiler knows from its name (`v2_target`); `push` of one item, a dict's `get`, `len`, `max` and `min` of two ints or two floats, and `==` of two strings are done in place (`v2_push`, `v2_got`, `v2_len`, `v2_most`, `v2_same_text`). `exec` writes its program's input, reads both outputs and waits for its end (a pidfd) in one `poll` loop: a helper thread can fail to start under a memory limit. Ctrl+Z also stops `exec`'s program and `parallel()`'s copies (`v2_copy_pids`). The program runs on a thread with a run's stack (1.3, `v2_stack_for`), guard at 7/8; under `ulimit -v` on none above a quarter of the limit but the last, and on that only where it leaves the values 4 MiB (16 with a recursion limit above 10,000), with one malloc arena; the thread that writes held output has 256 KiB. If none starts, it runs on the main thread with half the free address space, at most 8 MiB and within `RLIMIT_STACK`, in whole MiB (else 256 KiB), touched first and guarded the same way (`main_stack_room`, `touch_stack` in `builtins.c`).

**Cycles** (`gc.c`). A container refers to older ones when it is made, so a cycle has a list or dict that a container was stored in later (`v2_stored`; also host.c's back references), or the scope of a function in it. These are marked (`v2_mark`), the scope when it ends and something still holds it (`v2_leave`). When only the functions in its own names hold it, it goes at once, with them. A count that goes down costs only the count. Code that fills a list or dict nothing can reach yet uses `v2_list_add`, `v2_dict_put` or `v2_dict_add`, which mark nothing.

Trial deletion runs from the marked ones, at a mark (`look`):
- once 10,000 more of them live than the last collection left, or one more for every 160 bytes of the containers it found alive (a list of two) if that is more;
- once the values have 64 MB more than the last collection left them, or as much more as the containers it found alive have, as few marked ones may hold a lot. (Without the items of lists of numbers, which it doesn't look at.)

So walking what lives costs each mark and each byte O(1). `v2_held` counts the values' memory: a large block by its size, small ones by the 64 KB they come from. The small ones that a collection frees are set apart in batches (`v2_sweep`), and a batch counts again when it is used.

### 23.4 Conformance

`V2_TEST_BUILD=1` runs each test built that `v2 build` takes (a test it refuses by 23.1 skips, and one with a `built:` header); the C runtime is compiled once for all of them. CI runs it and `V2_TEST_BUILT_RUN=now`. `bench/diff.py --build-b` compares built against run.

### 23.5 Scripts run as their programs

Only for scripts without blocks: under `v2 FILE` a block runs as the run runs it. A buildable script with no engine builtin `exec`s its program, if every file it imports could be read at the start (a run looks again for one that couldn't, a program can't), from `~/.v2/cache/run/<script>-<files>` (`build/runs.rs`; `<files>` hashes this `v2`, the recursion limit, the start folder and every loaded file). Else it runs, and a run of 50 ms or more starts `v2 build FILE` at priority 10 in its own session with `V2_BUILD_FOR_RUN` (exit 4: a file changed). `.lock` (stale after 10 minutes), `.failed` (no retry); programs unused for 60 days go. Debug builds: only under `V2_TEST_BUILT_RUN`.

### 23.6 Programs with blocks carry the runtime

`build/carried.rs`, `v2rt/host.c`, `v2rt/v2host.h`. One implementation of blocks: `engines/` serves the compiled code; nothing of it is in C.

**The file.** `[this v2 as current_exe() reads][payload][trailer]`, written through `carry_in_place`. Trailer, the last 40 bytes: payload offset, length and sum (`carried::sum`, over the payload eight bytes at a time) and the recursion limit, which main picks the stack by (each u64 LE), `V2CARRY1`; it counts only when offset + length + 40 is the file's size. Payload: entries `name length u32, name, data length u64, data`: `prog.so`, `entry` (the script's path from its folder: its name), `src/<FileId>` for every file of the build's source map in id order (`path from the entry's folder \0 shown name \0 text`), and what `v2 build` compiled: `unit/<FileId>/<offset>` (a compiled block's library or program, a `build:` block's program), `go` (the run's Go library, 15.4), `extern/<FileId>/<offset>` (what the preprocessor printed for an `extern`'s `#include` lines, 16.11), `lang/<id>` for each compiled or `build:` language with blocks (empty: built; else the `LangNotFoundError`'s message, hint and detail, NUL-separated, raised where a block of it is reached, `carried::lang_missing`; `has_lang` of such a language answers from it, `lang_built`).

**Start.** `main` opens its own executable and reads the last 40 bytes before it reads arguments (`carried::locate`). Without a trailer the file is `v2` when it ends where its ELF image ends (after the section headers: `image_end`); a longer one is a program cut short or changed, and so is a payload that doesn't sum to the trailer's sum: `v2: this program can't start: its file was cut short or changed: copy or build it again`, exit 1, whatever the arguments. With a trailer no argument is `v2`'s (`Command::Carried`); `v2.toml` is looked for from the executable's folder up (18.1; errors: exit 2). `carried::run`, on the interpreter thread: the sources added to a `SourceMap` in id order and read by the run's lexer and parser, so FileIds, unit ids and spans are the build's; one `Interp` (`carried: true`) with a `FileScope` per file, which never runs V2 code; `prog.so` from a memfd by `dlopen("/proc/self/fd/N")`, else from a file in the run folder; then `v2_carried(host, prog, argc, argv, stack, early)`. The runtime's thread, signals, watchdog and run folder are a run's.

**Compiled blocks.** `carried::compile_blocks`, at the build: a host `Interp` (not `carried`) of the build's sources declares the `lang` statements (a failure is left for the run), reads each `#include` `extern`'s headers (`header_text`), and builds each block of a compiled language (`artifact`, `go_group`) or a `build:` language (`built_custom`; a language with `run:` too through `spec::built_view`) as a run builds one it reaches: the build cache (15.6), `v2.toml` of the build. In the program, `build`, `build_custom` and `build_go_library` take the payload's entry (`carried::artifact`) where a run takes the cache: a library from a memfd (kept open: `dlopen` knows a library by its path, and `prog.so`'s memfd is kept open for that too), opened, where its folder has libraries, through a link beside a link `beside` to that folder, so that its run path (`$ORIGIN/beside`, 15.7) finds one that the block links and that one finds by its own place what it needs (`beside_libraries`), a program from the build cache's entry named by its bytes' sha256 (`prog`, written there if missing or damaged; the run folder without a cache), as a run runs its programs from there; `block_engine` doesn't look for a `build:` language's programs, and `run_engine_block` runs the built program when the language has `build:`. `read_headers` takes the payload's text. `has_lang` is in the program's builtins (`v2b_has_lang`: `call` with id 0 names the runtime's builtin, `v2_carried_builtin`).

**The compiled code.** 23.2's C with `-fPIC -fvisibility=hidden -DV2_CARRIED -shared` and `v2rt` built the same way (its own cache key). Without `V2_CARRIED` (a program without blocks) every `V2_FOREIGN(v)` is 0 and `host.c` isn't built. A block is `v2_block_begin(file, offset, site, &go)` when it has args (`Interp::block_begin`: 12.1's steps before them, `reach_block` and what `run_unit` does before its args; `go` false for a definition block reached before, whose args then aren't evaluated; an error in a definition block's args goes to `v2_block_failed`, and the runtime keeps it as the block's, `unit_ran`), its args in order, then `v2_block(…)` (`run_block`, or all of `exec_block` without args); the runtime takes the args through `Interp.block_args`. `import … from`, `extern` and `lang` are `v2_engine_import(file, offset, site, n, out)`: the runtime's `import_values` gives each local name's value, waiting ones too (12.7), `extern_values` the functions (or `as`'s dict), `declare_lang` declares the language with its literal values; the compiled code declares the names by name as constants of the scope's frame (`v2_decl_named`), as the run's import does (the resolver's holders make that scope a frame). Each file's top-level frame is kept for the run (`v2_carried_top`): 13.6's and 13.7's `v2` selector reads it through `V2Prog.top` (`Interp::top_value`).

**The API.** Program → runtime (`V2Host`): `block_begin`, `block`, `block_failed`, `import`, `follow`, `call` (a function, or `h.method(…)` in one round trip), `plain` (a compiled block's or an extern's function whose arguments, eight at most, are null, bools, ints, floats, strs or host values: they and such a result cross as they are, without bytes; -1 for another function, which then goes by `call`), `get`/`set` (attribute or item; `get` a slice too), `len`, `str`, `to_data`, `iter`, `next`, `eq`, `release`, `stop` (exit at once: the output's reader went away), `flush_native` (16.7's flush: see Output), `interrupted`, `stopped` and `echo` (below), and the two last-byte cells of 2.4's line break, shared. Those up to `next` return 0 (value), 1 (error) or 2 (`exit()` ran in a V2 function called meanwhile). Runtime → program (`V2Prog`): `call` (a V2 function, with the place the runtime calls it from: the call's record has the program's site on that line, else the call of the runtime in progress), `release`, `depth` and `frame` (the V2 calls in progress: `Interp::trace_at` and `call_depth` read them with the runtime's own records, `run_for`'s, each above the calls in progress when it was pushed, so traces and 9.6's frame split are the run's), `name` (what a name is where the block being run is: DOCS 4.4's hint), `top` (a file's top-level name by now: not declared, a variable or a constant, with its value), `stdin_take` and `stdin_give` (what `input()` has read ahead, for blocks: 5.10). A panic in a `V2Host` function is caught there: exit 101.

**Values** cross copied, as tagged bytes (an answer in a malloc'd buffer that its receiver frees, a call's arguments in the caller's own, read during the call): null, false, true, int, float, str, bytes, list, dict, error; `fn` (a V2 function: the program's `Func *` with a reference counted for the runtime, its name and parameters; the runtime keeps one `Callable::Carried` per function while it lives, so 11.8's one stub per function holds); `host` (a value that stays in the runtime under an id: a handle, a function of a block, an error that came from there; with a handle's tag, type and 11.5's block for a type `to_data` can't convert; `native` marks a native pointer, whose messages are 16.6's); `wrote` (before the answer of a `call` that reached an extern's or compiled block's function, a waiting import's too: `[result or error, each argument as the call left it, raised]`, also when the call raised, as 16.8 copies back then, with each list or dict that was copied back inside one that wasn't); `same` (before a list or dict of such an answer that is still one the program sent, by its id there: what follows is what C's values gave it, its first items, each a value or `kept` where C left it alone, or its fields (`WRITTEN`), which the program copies into that one, `refill`, or a null when nothing was copied back; so a list or dict is kept as itself exactly where the run keeps it: an argument, and one C held a pointer to; the others are new, as the run's); `ref` (a list or dict open above: a value that holds itself arrives holding itself, so 10.5's messages are the run's). Below 1,024 levels (`X_DEPTH`) a list or dict crosses as null: past 10.5's 256 and JSON's 1,000, so the run's own error is raised first and a value nested without end can't use up the stack.

**Foreign values in v2rt.** `T_FOREIGN`, a leaf like a str (before `T_LIST`: the collector doesn't look at it): `Foreign {id, func, callable, native, tag, type, plain}`. Call, method call, member, index, `len`, `str` (in containers too), `to_data` and `for` go to the runtime with the operation's place, and so does an operator on one (`v2_binop`, `v2_neg`: the runtime's builtin of its sign, 11.7); `eq` goes there with the two ids only. A function's member is read and set there by the walker's `member_step` and `set_member`, and before its method's args are evaluated, `follow` does what the walker's method call does first: a waiting import settled (12.7), a Proxy's or a route's object fetched (13.4, `members_of`), else `no_member`'s TypeError with its hint; `type()` and 11.7's TypeErrors are made in C from the stored tag and type (`host.c` has ops.rs's `handle_hint`, builtins.rs's `number_error` and `str_arg`). Freed, its id is released at the program's next call of the runtime, never from inside a free.

**Errors.** Runtime → program: every field, the place as (shown file, line, col, the line's text, the caret's columns), the trace as texts, and the id the runtime keeps the `Rc<ErrorValue>` under (`Err.x`, an `ErrX`); `v2_report`, `e.<field>` and `v2_raise` read `x` when it is there, so an uncaught one prints as `render_error` prints it. Program → runtime: the id when it came from there (the same error back; `placed`, with the place and frames a throw in the program gave it when it had none), else its fields with (FileId, line, col) and its frames' texts. An uncaught `LangNotFoundError` is exit 3. A NameError's hint about a block (5.9) is written into the program (`NameSite.import`).

**Output.** The program holds its own output (`v2rt`) and writes it before each call of the runtime and before a V2 function called from a block returns; the runtime's `Out` holds nothing (`unbuffered`). A write of it that fails where a run would still hold the bytes (5.10) keeps them, so the failure comes at the end of the run as a run's does (6.5), not as an IOError at the block. Before each print, `input()`'s prompt and each flush, `flush_native` writes what a compiled block's library or an `extern` function left in its own stdout buffer (`native_first`), as `Out` does before the run's writes; its error is the write's. Before a call of the runtime only V2's own output goes (`v2_out_flush_held`, the run's `flush_pending` before a native call): native output waits for V2's next write, as in the run. What a print holds for 100 ms counts from either side's last write (`wrote_at`: `builtins::WROTE_AT`, which `Out` sets when the run would have written, not for a write it would have held), as from a run's one `Out`.

**Stops.** The stop path is the run's (6.5). It writes what the program holds as it writes `Out`: `write_pending`'s thread calls `v2_carried_held` (looked up in `prog.so` with `v2_carried_fork`; `carried::HOOKS`). After an interrupt the program stops where the walker calls `stop_if_interrupted`: wherever a try's body or catch is left (`V2_STOP_POINT`, which `Gen` writes only into a program with blocks: before the catch and the finally, at the body's and the catch's end, on an error leaving the catch, and on a `break`, `continue` or `return` that leaves a try, `Fun.tries`), a file builtin (`shorthand`), what `input` and `read_file` read, stderr text and a diagnostic (`v2_errout`, `v2_report_text`); `*interrupted` is the runtime's `INTERRUPTED`, and `stopped` is `stop_if_interrupted`. `exec` and `parallel` are the runtime's builtins there (`v2_carried_builtin`), so the watchdog stops their programs and copies on Ctrl+Z and ends them with the run. The runtime's `parallel` forks with `carried::fork_lock`: `v2_carried_fork` holds the program's output lock while the copies are made, and a copy drops what the program held for stdout and what `input()` read ahead; `f` is a `Callable::Carried`, so in a copy a block or a worker is refused as in the run's. `input(echo: false)` turns echo off through the runtime (`echo`: the run's `EchoOff`, `program_echo`), so its Ctrl+C path puts the terminal back and its Ctrl+Z path shows echo while stopped. The end of the program's output says what it lost or found closed (`*early` bits 1 and 2, `v2_out_ended`), so `end_run` doesn't report it again.

**Ending.** `v2_exit` (the end, `exit(n)`, after an uncaught error's report) ends the program's output, then `longjmp`s to the innermost entry from the runtime: `v2_carried` returns the code, or a V2 function called from a block returns 2, the runtime unwinds with `Flow::Exit`, and the program's caller of the runtime exits again. `carried::run` then ends as `run_script` does (`runtime::end_run`: `shutdown_sessions`, late output, notes, `reported`), and `main` stops the watchdog and removes the run folder.

**Not as a run:** a V2 error that comes back through a language is a copy with the same fields and frames, its data copied too. The program lets go of values in its own code's order and collects cycles with `v2rt`'s collector (23.3: trial deletion, container-only cycles too), not the walker's (5.1): 0.1's rule binds the VM and machine code, and a built program shows the difference only through another language's finalizer (a Python `__del__`); the tests that show it have a `built:` header (22.2).

### 23.7 `--pack`: the languages in the program

`build/trial.rs` (the trial run), `build/packlist.rs` (the list beside the script), `build/packed.rs` (what goes in, and the packed program's use of it). For the worker and run languages of 23.6's programs, without the ones `v2 build` compiles, and for the libraries that `extern` and compiled blocks load (`Compiled::loads`); a program with none of these is built without a trial run, with a note, and one whose trial run used nothing to pack has no copy to unpack.

**The trial run.** The program is built as 23.6 builds it, with a payload entry `trial` (the script's folder, which its blocks and `script_dir()` have), in the build cache's temp folder, and run once with ARGS on `v2 build`'s own stdin, stdout and stderr. Exit code 0 or 130, or an end by SIGINT, packs; any other end writes nothing and leaves the program that was there.

**The recorder** is one thread of `v2 build` (ptrace answers only the thread that attached). It forks the program behind a pipe, attaches with `PTRACE_SEIZE`, then lets it exec under a seccomp filter whose `SECCOMP_RET_TRACE` stops 14 calls that name a file (`TRACED`: open, stat, access, readlink, exec and their `at` forms) and nothing else. It follows forks, threads and execs; a child that stops before its parent's fork event waits in `early`. A group stop (Ctrl+Z: V2 stops its workers and itself, 6.5) stays one until SIGCONT, with `PTRACE_LISTEN`; `v2 build` ignores SIGTSTP once it has started the program, which ignores it only where V2 did, stops when the program itself has, and continues it after (a program that stopped a moment after `v2 build` had nobody to continue it). When the program ends the thread ends, and `PTRACE_O_EXITKILL` kills what it left. The filter needs `PR_SET_NO_NEW_PRIVS`, so a setuid program has no other user's rights in a trial run. SIGINT is blocked in `v2 build` meanwhile: Ctrl+C ends the program only.

**Whose a process is.** Before it starts a language, the trial's V2 calls `access("\x01v2-lang/<id>")` (`trial::mark`; `exec()` marks with `exec()`, a compiled block's own program with `block()`, a version probe with `probe()`, which the report leaves out). The next process that thread forks, and all below it, are that language's, until one of them runs another program: its files, and those of what it starts, aren't recorded, and `others` has their paths for the report (a script's `#!` interpreter too), and the language's own program where a process started it by its name alone, which `PATH` won't find. V2's own process and `parallel`'s copies have no mark: another program that one of them starts is that of a compiled block's function or an `extern` one, and counts as compiled code's. Of V2's own files only the libraries it opens are kept (`libs`: `extern`'s, and what compiled blocks link), and of a compiled block's program too. The language's program is what its first process ran last, with V2's own arguments still at the end: so a version manager's shim or `#!/usr/bin/env` gives way to what it ran, and the files it used are dropped (what a program of `exec()` or a compiled block becomes is another program instead, and so is what a language's becomes once it has opened its block (`LangRun.block`: the first file that this process opens in the run folder), unless that one is given the block's path too, alone or inside an argument: then the first was a wrapper that looked into it). `#!` lines are read by hand (the kernel's own exec makes no call). Other last arguments: exit 1, `name the program itself`.

**What is packed.** A recorded file that exists and that the user may read, that the run didn't write and ARGS don't name, when its name (one with `..` in it: the same name without, when that is the same file; `place`) or its real path is
- in the project folder (`cfg.root`), whichever languages were chosen, but not in a `__pycache__`, not a venv of a language left to the machine, and not a hidden name of the home folder when the project folder holds the home folder: files the languages read, programs they start, libraries V2 opens; or
- for a chosen language, in `SYSTEM` (`/usr`, `/lib*`, `/bin`, `/sbin`, `/opt`, `/nix/store`, `/gnu/store`), in a folder its program is installed in (`installed_in`: `../` of its `bin`, else its own folder, but never one the home folder is in, nor `~/.local`), or in `~/.local/lib`.

The run wrote a file whose change time (ctime) is that of the trial's executable or later: `v2 build` wrote that last, and a write, a rename and a link by any process change it, while opening a file to write doesn't (SQLite opens every database so). ARGS name a file or folder by the whole argument or by what follows its first `=`; a folder the script is in names nothing. Both tests are for files: a folder that the run made or ARGS name goes in by itself.

Never: `/proc`, `/sys`, `/dev`; in `SYSTEM`'s folders, `OWN_LIBS` (glibc's libraries, libcuda, libnvidia), which work only with the machine's loader or driver. Only by a line of the list: `MACHINE` (zoneinfo, locale, gconv), read at fixed places. Each link on the way is packed as a relative link. The report names the project's files and those of `installed_in`'s folders by their first name there, those that a link leads out of the project for by the folder it leads to (`led_to`), and counts `SYSTEM`'s; `not packed:` has the languages left out, the programs started (by a language, the project's own are packed; `exec()` and compiled code look for theirs where the program runs), the libraries V2 loads from the machine, the files from elsewhere by folder (not `MACHINE`, `/etc`, `/run`, `~/.v2`), and the project's files that the run wrote or ARGS name. A language that was started and that no block, `import` or `@import` names is treated as one that is named.

**The list.** `<program>.packlist`, beside the program, is read before the trial run and added to after the program is written, so a build without a program adds nothing; when only the list can't be written, the report is printed and the exit code is 1. It is locked while a build adds to it (`List::add`), and a line that another build of the program added since this one read it isn't added again; the program has what the list named when its build started. It has to be the user's or root's, link and file (exit 2 else): it chooses what of this computer goes into a program that is given away. What a language used and no line that counts for it has goes to its end, each file, link and folder at its real place (so what one path needs is several lines, and no line needs another's links), under `[<id>] <command>`; V2's own libraries, and project files of a language left to the machine, under `[project]`. A project's file that a link leads out of the project for has a line by its name in the project, which makes it the project's when the list is read. A file that two languages use has a line under each, so that either can be packed alone, but for the project's files outside a venv, which go in whichever languages do; a new header always has a line, its program's. A link to a folder, and a folder nothing is packed in, end in `/.`: only themselves. Links under the home folder, `/tmp` and `/run` that are neither in the project nor in an installed language aren't added, and a command is kept with its folder's links resolved: fnm's `node` is reached through a link that each shell has its own of. `[<id>] <command> <- <program>`: V2 started that program, a version manager's shim, and it ran the command. Paths in the project are relative to the list's folder. A name no line can hold (a line break, a space at its end) isn't added.

Its lines join the trial's files of the same language and pass the tests above but those for reading, written files, ARGS and place (one that can't be read ends the build: exit 1); `OWN_LIBS` stay out (`only the machine's own works there`), and so do the program itself and its list, under any line or none. A folder's line stands for what is in it now, through links to folders too, each once, but not through one to a folder it is in itself. Under a header without a command lines count for whatever program the language runs on; under one with another command than the language's now, only its files in the project count, and not a venv's.

A language the run didn't start is packed when a section has the program that V2 would start for it now (`Packing::engines`, by path, else by real path, against the header's command and what follows `<-`; the last section when V2 finds no program now), that program's real file has a line that counts, since a link may lead to another one now, and every line that counts for it is there; else nothing is built (exit 1), as nothing shows that it would start. One that no section has a command for is reported and left out, but nothing is built (exit 1) when `--pack=…` names it. A language only the list names is reported and left out. The programs that must be on the machine are reported for this run only.

**The file.** `[v2][packed files][payload][trailer]`. The payload's entry `packed` is a list as the payload is: `f<path>` (runs, mtime, size, then the sum and the length of what stands for it in the program), `l<path>` (its target), `d<path>`, `@<id>` (version, then the command, NUL between), `>` (the script's folder). The trailer's sum covers the list and not the files, which every start would have to read; each file's own sum is checked when it is copied out. A file stands there in pieces of 1 MB (`PIECE`; the first one that comes short is the last), as long as the file was when it was opened, so one that something writes to meanwhile ends there, each its length (u32) and an LZ4 block (`build/lz4.rs`, the format as others write it), or the bytes as they are where a block isn't shorter: a length of the piece's own size says so. Pieces are compressed on up to 8 threads, or on the build's own when none can be started. The program is made in the build's temp folder (`whole`) and copied from there, so a build ended meanwhile leaves nothing beside the script; 15.6's sweep takes what it left. `lz4.rs` takes the longest match of the last 16 places with the same hash, and one from the next byte if it is longer.

**A start.** The files are used from `~/.v2/cache/packed/<sha256 of the list, 32 hex>/`, which stands for `/`. Every start checks that each file is there with its size, and each link and folder; else the folder is made again (a temp folder, renamed: 15.6; the old one goes just before). Without a home folder, or where it can't be written, they go into the run folder (20.3) at each start. A wrong sum or a list that doesn't fit the file: 23.6's `cut short or changed`, exit 1. A copy has a link to its program, `.of` (of several with the same files, which share it, the one started last). A start that makes a copy first removes those of the same program's older builds, those whose program is gone, and those unused for 60 days, but not one in use (15.6): a program that runs holds its copy (`take`), also when another start's came first. Files are 0600, or 0700 when they run; mtimes are kept, as a `.pyc` counts by its `.py`'s.

The copy of the script's folder is the folder of the sources (frames' `file`, `require`, `sys.path`), and the config is the packed `v2.toml` (an empty one is packed when there was none, so none above the copy counts). `script_dir()` stays the program's folder (`V2Host.dir` is set in a trial run only). `registry.rs` `resolve` asks `packed::engine` first: a packed language's command runs from the copy without a probe, with the packed libraries' folders first in `LD_LIBRARY_PATH`, unless `V2_LANG_<TAG>` names another. `packed::hint`: a missing module's hint says what the program has, where there would be none or one that says to install it.

**Limits.** glibc must be as new as the build machine's. Paths fixed in a program or a file aren't moved: Lua's `/usr/share/lua`, Perl's `@INC`, an editable install's `.pth`; a program from Nix or Guix names its own glibc's loader, which isn't packed, so it shouldn't start elsewhere (not tried). `LD_LIBRARY_PATH` reaches every program a packed language starts: its own program needs it there too (`sys.executable` in `multiprocessing`), and nothing tells the two apart. `V2_LANG_…` of the trial's environment counts for the trial (its language is packed); other environment variables aren't carried.
