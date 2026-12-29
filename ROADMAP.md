# V2 Roadmap

The build plan, and the one place that says where V2 is. [DOCS.md](DOCS.md) says what V2 does,
[INTERNALS.md](INTERNALS.md) how, and this file in what order and what's done. Each step's details
(what was built, what reviews found, the numbers) are in its commit message: `git log`.

## Where we are

| | |
| --- | --- |
| **Current phase** | None: Phases 0 to 17 are done |
| **Next task** | Undecided: what the next version takes from "Open" and "Plans" |
| **Released** | v0.3.3 (2026-12-29: Phase 17). v0.3.2 (2026-12-29: Phase 16). v0.3.1 (2026-12-28: Phase 15). v0.3.0 (2026-12-28: Phases 13 and 14). v0.3.0-alpha.2 (2026-12-22, a pre-release: Phases 11 and 12). v0.3.0-alpha.1 (2026-12-18, a pre-release: 10.7 and 10.8). v0.2.0 (2026-12-16, Linux; the first with `v2 build`). v0.1.0 (2026-12-08) |
| **Last update** | 2026-12-29 |

## What V2 is made of

- **The host language** (`src/syntax`, `src/runtime`): lexer, parser, resolver and static checks,
  the values, the builtins and the modules.
- **Three ways to run a program:**
  - interpreted: a tree walker plus a bytecode VM for functions and loops (INTERNALS 5.12);
  - JIT: copy-and-patch machine code for the VM's code on x86-64 (5.13);
  - compiled: `v2 build` turns a script into C linked with its own C runtime, `v2rt` (ch. 23); a
    script with blocks carries V2's runtime, which runs them, with its compiled blocks built in
    (23.6); `--pack` puts the languages in the file too (23.7).
  - From its second run, `v2 app.v2` runs a block-free script that took 50 ms or more as its
    built program (23.5).
- **How other languages get in:**
  - `@py`, `@js`, `@ts` and `@lua` blocks run in worker processes over VEP/1 (ch. 8, 9);
  - `@c`, `@cpp`, `@rust`, `@zig` and `@go` blocks are compiled and loaded into the process (ch.
    15);
  - `@ruby`, `@java` and `@cs` are run languages (17);
  - custom languages, `run`, `build` and `adapter` (17);
  - `extern` for native libraries (16);
  - `@export` and `import` (`@import` in blocks), handles and callbacks across all of them (11,
    13).
- **Linux on x86-64 only** (since 2026-12-07; the code since 10.3 and 10.7). v0.1.0-alpha.2 was
  the last build for Windows and macOS.

## Rules

1. A box is checked only when its tests pass: `cargo test`, clippy clean, the `.v2` tests built
   (`V2_TEST_BUILD=1`) and as cached programs (`V2_TEST_BUILT_RUN=now`), then CI green.
2. Phases go in order. Nothing from a later phase is stubbed in early.
3. The docs are the spec. If code and docs disagree, one of them is fixed on purpose, in the same
   change.
4. Every fixed bug gets a test that fails without the fix.
5. Keep "Where we are" and the current phase's boxes current.
6. Versions are plain numbers from here on: 0.3.0, then 0.3.1 or 0.4.0. No more alphas or betas
   (my call, 2026-12-22); the ones already published keep their names.

## Done

- **Phase 0, host core** (2026-11): the language on its own, with source maps and spans,
  diagnostics, lexer, parser, static checks and the walker.
- **Phase 1, Python, JavaScript and TypeScript:**
  - child processes and the watchdog, the engine registry and toolchain discovery;
  - VEP/1 and sessions, handles, imports and packages, errors and output across languages;
  - language lifetime, parking, variable slots, and the interpreter's first speed work (1.15).
- **Release gate and pre-publish** (2026-11-10 to 11-19): v0.1.0-alpha.1 and alpha.2; 23
  newcomer rounds (fresh systems and fresh agents following README and DOCS); llms.txt.
- **Phase 2, compiled blocks and native libraries:** `extern` (libffi), and C, C++ and Rust blocks
  with calls into other languages.
- **Phase 3, custom engines:** `run` and `bridged` kinds, `define_engine`, the built-in run
  engines, the conformance kit (`tests/tools/vep_check.rs`). Pull request #2 by IgorCielniak built
  the first version.
- **Phase 4, compiled functions:** the bytecode VM, loop regions, and everything a function without
  a frame can hold.
- **Phase 5, finishing on Linux:**
  - `#!` lines, and `v2 check` for undeclared names;
  - static members of imported classes;
  - `extern` structs, out-parameters, callbacks, variadics and `#include`;
  - containers and callbacks in compiled blocks, and Cargo crates;
  - closures, and Lua's adapter built in.
- **Phase 6, finishing and optimizing on Linux:** Linux only; Zig and Go blocks; interpreter
  speed, cross-language calls and startup. v0.1.0 published 2026-12-08.
- **Phase 7, machine code:** copy-and-patch stencils for every op, and cheaper compiled calls.
- **Phase 8, `v2 build`:** a plain V2 program as one native file (and `--ape`, an Actually Portable
  Executable, removed in 10.7).
- **Phase 9, speed** (2026-12-09):
  - JSON straight between values and text;
  - typed C for number code in built programs;
  - block-free scripts run as their built programs;
  - `parallel(items, f)` on forked copies;
  - a native tier for hot number code, later removed in 10.2.

## Phase 10: finish V2 (done 2026-12-18)

Planned 2026-12-15: trim what doesn't pull its weight, fix the known bugs, cut the docs to what
helps, then a release. The plan: three ways to run a program (interpreted, JIT, compiled) and
Linux only.

- [x] **10.1** Stale help and docs lines (`v2 --help` said `cache clean` wasn't built; doctor's
      description); `bench/callgrind.sh` removed.
- [x] **10.2** The native tier removed; machine code stays, as it measured 1.6 to 3.7 times faster
      than the VM on number code. Hot number code in scripts with blocks, and in first runs, is
      now machine code (fib 9.5 ms with the native tier, about 100 ms now; Python 163).
- [x] **10.3** Windows and macOS code removed from `src`, with the PowerShell installer and the
      tests that ran only there: 7,255 lines out. `--ape` stayed until 10.7.
- [x] **10.4** Bugs, each with a test that fails without its fix:
  - a relative HOME broke `v2 build`;
  - a built program on the main thread's stack crashed (SIGSEGV) on deep recursion under a tight
    `ulimit -v`;
  - a compiled block's unfinished line ran into an error report;
  - Ctrl+Z sent to v2 alone left `parallel`'s copies running (in the interpreter and in built
    programs);
  - a panic in a copy (exit 101) now has a test.
- [x] **10.5** Docs: INTERNALS cut to about a tenth (743 KB to 86 KB), Linux only, every section
      number kept; this file rewritten (the progress log is in `git log` now); the code map updated.
- [x] **10.6** A final review, then the release.
  - [x] Interpreted against built: 581 programs (400 generated) the same byte for byte; the other
        447 hold what `v2 build` refuses (blocks, `@import`).
  - [x] A security review (threat model: another local user, hostile data, files in the folder
        tree, the installer). Fixed, each with a test that fails without it:
    - a missed key 32,768 characters long aborted v2 and built programs under `ulimit -v 1 GB` (the
      "did you mean" distance used a whole table; now the band within 3 of the diagonal);
    - `v2 build` staged its program under a name another user could plant a link at;
    - the error report printed control characters from data raw (a key, `int`'s argument), so
      data could retitle or clear the terminal;
    - under umask 002 the build and run caches were group-writable, and `v2 app.v2` ran the
      program found there.
  - [x] `v2.toml` was read from any parent folder, `/tmp` too, where another user can put one: one
        that another user owns is skipped now (my call), and `v2 doctor` names it.
  - [x] CI (minimum versions) caught a race: a stop signal right after `exec` started its program
        left that program's own children running in built programs; v2rt now publishes the child
        at the fork, with the stop signals held, as v2 does under the watchdog's lock.
  - [x] v0.2.0 published 2026-12-16: the tag is on `7976df1` (CI green), its files were built
        from that commit by release.yml, and its notes have a "Removed" section.
- [x] **10.7** Only what works now, on Linux on x86-64 (my call, 2026-12-17: plans stay out of
      the code and DOCS until they are built):
  - `v2 build --ape` removed: it promised macOS, Windows, the BSDs and ARM, and never ran there;
  - code that runs only off Linux or x86-64: the adapters' Windows branches, the JIT's fallbacks,
    ARM's `char` rule, run-engine rows only other systems used, a Windows long-path stub;
    `main.rs` refuses to build for other targets;
  - `len()` of a string `+=` grows is the count it keeps, in v2 and built programs (800,000
    appends: 10.3 s to 69 ms; with "é", 255 s to 81 ms);
  - `float()` and float literals read an exponent of 655,360 or more whole (`float("1" + a
    million zeros + "e-1000000")` was `inf` in `v2`, `1.0` built).
- [x] **10.8** `@py` on PyPy (2026-12-18): `[engines.py] command = ["pypy3"]` already worked
      (596 of 628 tests the same; the rest are PyPy freeing objects later or wording its own
      errors); the py adapter's traces, shadow hints and datetime type names now read as on
      CPython. Plain Python code 4-5x faster, calls the same, start-up 0.1 s slower (DOCS 5).
- [x] v0.3.0-alpha.1 published 2026-12-18 as a pre-release: the tag is on `fecb89e` (CI green),
      its files were built from that commit by release.yml, and its notes have a "Removed" section.

## Phase 11: the syntax refresh

Planned 2026-12-19: one way to write each thing. An old spelling is an error that names the new one,
and nothing else changes: each step runs every test program with the old binary on the old files and
the new binary on the rewritten ones, and explains each difference.

- [x] **11.1** Short functions: `x => x * 2`, `(a, b = 2, ...rest) => a + b`, `() => 1` and
      `(x) => { … }`; an anonymous `func(…)` is a `SyntaxError` that names them, and the named
      `func f() { }` stays. `=> {` always starts a body, so a dict after `=>` goes in parentheses.
- [x] **11.2** Every statement header may be wrapped in parentheses (`for (x in xs) { }`), never
      must be; `catch e { }`, `catch (e) { }` and `catch { }`.
- [x] **11.3** Strings fill in `${…}` without an `f`; `f"…"` is a `SyntaxError`.
- [x] **11.4** Builtin names: `from_json`, `to_json`, `to_data` and `env`.
- [x] **11.5** Error type names: `UnknownLangError`, `LangNotFoundError`, `LangCrashError`,
      `TimeoutError`, `ExitError`, `ConvertError` and `LibraryError`.
- [x] **11.6** "engine" becomes "language": `lang NAME { run: …, adapter: … }` replaces
      `define_engine`, `has_lang` replaces `engine_available`, `[lang.NAME]` in `v2.toml`
      (`program` for a built-in), `V2_LANG_<TAG>`; a command may be a string split into words.
- [x] **11.7** `build:` for compiled custom languages:
      `lang cx { build: "cc -x c {file} -o {out}" }` compiles each block once (cached by its text,
      the command and `ext`) and runs the program as a `run:` block; a failed build is a
      `BuildError` on the `.v2` line. With both `run:` and `build:`, `v2 FILE` uses `run:` and
      `v2 build` uses `build:` (my call: blocks are interpreted when the program is, and compiled
      when it is).
- [x] **11.8** One `import` in V2 code for files, blocks and packages: `import { a } from stats`,
      `import py.numpy as np`; `@import` stays inside blocks and is a `SyntaxError` in V2 code.

## Phase 12: built programs carry their languages

My rule (2026-12-19): blocks are interpreted when the V2 program is interpreted and compiled when it
is compiled; a language that only has an interpreter goes into the executable with only what the
program uses. How it works is in INTERNALS 23.6 and 23.7; I said yes to 12.1-12.4. `v2 FILE` doesn't
change, and a program without blocks builds as before.

- [x] **12.1** `v2 build` takes blocks. The V2 code is compiled to C as before, into a shared
      object; the executable is the V2 runtime with that object and the sources after it, and the
      runtime does what blocks need through one API. Checked built against run on the tests that
      `V2_TEST_BUILD` skipped before this step.
  - [x] **12.1.1** The runtime carries a compiled program; action blocks (worker and run
        languages) with their args, values, functions passed in, handles and errors. 109 tests
        with blocks build now (349 still hold what isn't built), each the same built as run.
  - [x] **12.1.2** Definition blocks, `import … from` blocks and packages, `@import … from v2`,
        and what waits for its language. 256 tests that were refused build now (93 still are);
        built, 540 pass, and 11 below differ.
  - [x] **12.1.3** Compiled blocks and `build:` languages built by `v2 build` and carried in
        the file; `extern`, `lang`, `has_lang`. 90 tests that were refused build now (3 still
        are: a `lang` value V2 code computes, and `parallel()`); built, 557 pass; 8 differ in the
        order of a compiled block's own output (12.1.4), and 24 make a block fail to compile on
        purpose, which stops `v2 build`.
  - [x] **12.1.4** Ending and interrupts, output order (a compiled block's or an extern's own
        stdio output too) and `parallel()` as `v2 FILE` has them. My call: `v2rt` keeps its own
        release order and collector (0.1's rule binds the VM and machine code; a built program
        shows the difference only through a finalizer, as on PyPy), written in DOCS 15.1; the 11
        tests that show it have a `built:` header. Built, 612 pass; the 24 skipped make a block
        fail to compile on purpose or hold a `lang` value V2 code computes.
- [x] **12.2** `v2 build --pack`: a trial run records the files the languages use, and they go
      into the executable (Python 9.4 MB, Lua 0.3 MB, Node 130 MB). My call: whatever a language
      runs on is packed, PyPy and LuaJIT too, and `--pack=py` chooses.
- [x] **12.3** The list file: each trial run adds what it used to a plain list beside the script,
      `app.packlist`, and the program gets all the list names; lines can be added by hand.
- [x] **12.4** The packed files compressed (LZ4, my own code): Python's 11.2 to 5.5 MB, Node's 130
      to 55 MB. The first start of a program with Node takes 196 ms instead of 168, later ones the
      same.
- [x] v0.3.0-alpha.2 published 2026-12-22 as a pre-release of Phases 11 and 12: the tag is on
      `afb329c` (CI green), its files were built from that commit by release.yml. Fixed after it: a
      worker's last second doesn't count its waits for a CPU, a caught write error to stdout isn't
      reported again, `@py` values whose class can't be hashed, and builds at once that add to one
      packlist.

## Speed

The table (ms, each the lowest of 33 medians from `bench/compare.py`, as other programs ran beside
it on my machine, 2026-12-27; starting is in it: 1 ms for a first run, 0.6 built, 7 for Python, 15
for Node):

| | first run | built | Python 3.14 | Node 24 | C -O2 |
| --- | ---: | ---: | ---: | ---: | ---: |
| fib | 82 | 2.7 | 179 | 42 | 2.3 |
| loop | 46 | 2.7 | 533 | 29 | 4.7 |
| while | 70 | 3.0 | 746 | 30 | 4.6 |
| primes | 13.2 | 4.7 | 109 | 22 | 4.5 |
| floats | 55 | 4.4 | 319 | 25 | 4.0 |
| calls | 37 | 2.4 | 144 | 20 | – |
| closures | 95 | 18.2 | 104 | 32 | – |
| lists | 27 | 8.9 | 86 | 70 | – |
| dicts | 32 | 9.2 | 83 | 29 | – |
| strings | 50 | 15.9 | 58 | 61 | – |
| errors | 49 | 9.3 | 244 | 106 | – |
| text | 57 | 13.0 | 129 | 82 | – |
| jsonio | 39 | 19.6 | 72 | 58 | – |

- A block-free script that runs 50 ms or more matches the "built" column from its second run (10.2).
- The same programs and sixteen more with ten times the work, starting taken off; against Python
  each in its faster form, as written or with its code in a function (24 programs, the least of 6 to
  30 runs in turns; median and worst):

  | | of Python's time | of Node's time |
  | --- | ---: | ---: |
  | a first run | 0.34; closures 1.1, strings 1.0 | 2.1; closures 25, calls 19, nbody 13 |
  | built | 0.07; strings and JSON 0.35 | 0.55; closures 4.7, trees 1.7, the others 1.0 or less |

- Before Phase 13 (v0.2.0's code, 2026-12-16): first runs fib 102, loop 94, while 147, primes 13,
  floats 228, calls 146, closures 161, lists 76, dicts 107, strings 115, errors 148, text 170,
  jsonio 89; built fib 8.3, loop 2.8, while 3.3, primes 4.8, floats 4.8, calls 69, closures 60,
  lists 47, dicts 62, strings 95, errors 34, text 101, jsonio 83.

## Phase 13: speed (done 2026-12-24)

My call, 2026-12-22: V2 gets as fast as it can be before 0.3.0. Measured on 24 programs
(`bench/` and sixteen everyday ones), median wall times.

Goals: no program slower than Python, first run or built, and built programs within 1.5 times
Node's time at the median. A step was kept only when its numbers beat run-to-run noise and
nothing a program prints changed (`bench/diff.py` against the binary from before the phase).

| 24 programs | at the start | at the end |
| --- | ---: | ---: |
| slower than Python in a first run | 18 | 0 |
| slower than Python built | 6 | 0 |
| built, against Node's time: median | 1.9 | 0.2 |
| built, against Node's time: worst | 6.1 | 0.7 |

- [x] **13.1** Built programs, calls: a call whose function can't change goes straight to its C, its
      arguments stay the caller's, and builtins and methods are found by the build, not by name.
- [x] **13.2** Built programs, lists and dicts: read and written where they are. The build proves
      what every name, item, field and result can hold and how long something else keeps a value
      (INTERNALS 23.2), and leaves out the tests and the counting. Small lists, dicts and texts
      come from lists of freed ones, their items with them.
- [x] **13.3** Built programs, number code: a `throw`, a list or a call no longer sends the whole
      function to the general code.
- [x] **13.4** First runs: machine code for indexing, members, method calls, builtins, functions
      that make functions, returns and `for x in xs`.
- [x] **13.5** Strings, JSON and memory: f-strings in one piece, strings grown in place, sort by
      the bytes of the keys, JSON parsed first and looked through only when something is wrong.
- [x] **13.6** Start-up, and big data between languages, 1.5 to 4 times as fast. `@py` starts in 21
      ms (30 before), `@js` in 24 (25).

## Phase 14: finish 0.3.0 (done 2026-12-28)

- [x] **14.1** A last check of everything:
  - fresh readers went through the code of Phase 13, of 14.3 and of the fixes that followed, and a
    second one tried to refute what each found. What was left is fixed, with a test that fails
    without the fix wherever a test can see it, and much of it was older than Phase 13: Ctrl+Z
    beside `exec`, struct layouts that the C compiler has otherwise (it checks each one now), files
    of the build cache cut short;
  - the published tests of alpha.2 with its binary and with this one (649 programs: 27 differ, each
    on purpose), the two in turns over one cache (614 programs), run against built, the tests from
    the cache and with machine code from the first call, every fuzzer (16,700 programs, none
    differs), the address and undefined sanitizers, 365 broken copies of the build and its runtime
    (all but six fail a test: five of those do the same or only cost time or memory, the sixth shows
    under the sanitizers), and CI, whose oldest versions showed two more: with glibc 2.35, and with
    any where malloc had three free gaps, the memory of small values went back to the system and
    came again each time; and a C block with `-pedantic -Werror` didn't compile with gcc 11.
- [x] **14.2** README (half as long), DOCS (an eighth shorter), INTERNALS (every chapter held
      against the code), this file and `llms.txt`.
- [x] **14.3** Bloat out: code nothing uses, doubled helpers, tests that check the same thing, what
      was left of Windows and macOS. The tests from before it print the same (829 programs; 7
      differ, each on purpose).
- [x] **14.4** What blocks take, and what errors say (2026-12-26):
  - C and C++ functions as they are normally written, `Result`, lists of text and an edition of its
    own in Rust, Go by the rules of the Go that is there, `bytes` into and out of compiled
    functions, the constants of an `extern`'s headers; a built program's plain calls take 0.1 µs, as
    a run's do;
  - a Python error's cause, notes and `Did you mean`; names from the table that a Lua block returns
    and from `module.exports`; the script's arguments in blocks; how a name that a block lacks gets
    in;
  - V2's own errors: `div(a, b)` where a float stands for a whole number, and what V2 writes for
    methods that are builtins, operators or loops here;
  - four reviews found 56 problems in it: 52 are fixed, with a test wherever one can see it, and
    four are left, two of them documented and two harmless;
  - less memory, disk and time: lists of numbers with 8 bytes an item in built programs (a sieve of
    20 million takes 22 MB, not 308), their texts read eight bytes at a time, files and what `exec`
    gives in memory once instead of twice, loops over a text's lines without a list of them, a first
    run with many functions, rows of JSON or large dicts in 15 to 40% less memory and about half of
    the time (a million functions 380 MB, 640 before), big values made again and again without new
    memory from the system each time (1.5 to 10 times as fast), memory that values of one size had
    free for those of another, calls between languages on a single CPU in 13 to 24 µs (26 to 120
    before); `v2` itself 7.8 MB (8.9), a built `print("hi")` 160 KB (430), and a cache that drops
    what 60 days didn't use. Its reviews found 63 problems in it: 52 are fixed, with a test wherever
    one can see it, and the other 11 are narrow cases that cost some memory or time, or were there
    before;
  - the `.v2` tests run several at a time, so a whole suite is one call.
- [x] **14.5** v0.3.0 published 2026-12-28: the tag is on `831fe56`, its files were built from
      that commit by release.yml. CI was green on it at the second attempt: in the first a test of
      mine failed that wanted two threads to have a CPU each (`835c429`). Every sentence of the notes
      was tried on alpha.2 and on this build: 82 of 116 claims held as they were, 32 were
      made exact before it went out.

## Phase 15: what V2 says when something goes wrong (0.3.1, done 2026-12-28)

- [x] **15.1** A check of the errors and of how V2 handles them (2026-12-28): 14,239 programs with
      mistakes in the syntax, at run time, in `try`, on the command line and in `v2.toml`, in the
      blocks of other languages and in native code, and 49 real programs given bad input. V2 never
      crashed or hung. 75 findings held when a second reader tried to refute them: one wrong result,
      a few things that misbehave, and about 70 messages that name the wrong place, give advice that
      doesn't work, or give none.
- [x] **15.2** All of them fixed, each with a test that fails without the fix:
  - a built program gave the value of a `return` in a `finally` that a `break` or a caught `throw`
    cancels; its `parallel()` took half a second more when an item failed at once; `v2 build` said
    "built" about an `import` with a syntax error; an error in a JavaScript exit handler left exit
    code 0; Ctrl+C on `producer | v2 x.v2` was taken for the end of the input;
  - the syntax: a misspelled keyword is named; a missing `{`, the `}` of `${…}` and the `;` or `)` of
    an `extern` are shown where they are missing, and so is the bracket that closes nothing; hints
    about what other languages write (`!==`, `x // 2`, `pass`, types) fit the mistake;
    `catch ValueError { }`, which caught every error, and `if x => 1 {`, which was always true, are
    errors;
  - at run time: where a null in an operator, a `for` or a `[ ]` came from, by V2's scopes;
    `from_json` in plain words, at the right line; why `exec` can't start a program; advice about
    numbers in a text that gives the right number;
  - blocks: a mistake at a block's end is told in the block, not where it is called; a missing
    package gets its hint in `@py` too, as in `@js`; errors in C++ templates, headers and crates name
    the block's line; a panic of Go or Rust and a failed `assert` are at their line;
  - a crash in native code prints the function V2 had called, its line and the reason before the
    signal ends the process;
  - the command line and `v2.toml` say what is wrong with a language's program, and in which table a
    key belongs.
- [x] **15.3** Readers who hadn't written the fixes tried to break them, in four rounds: 79 more places
      where a fix fell short or its new advice was wrong. Fixed too, with tests.
- [x] **15.4** v0.3.1 published 2026-12-28: the tag is on `6f767b0`, its files were built from that
      commit by release.yml. Each of the 71 claims of the notes was tried on 0.3.0 and on this
      build: 55 held, 15 were made exact, and one shows only with an older Lua, which CI has. That
      found two more faults, fixed before it went out: a fatal error of Go's own ended with exit code
      4 and a second error (`cccb44e`), and a missing `{` inside a call was told at the call's end
      (`08fded7`).

## Phase 16: what a reader of the repository pointed out (0.3.2, done 2026-12-29)

A friend read the README, the docs, some V2 and the Rust code (2026-12-28).

- [x] **16.1** One name is imported and exported without braces, `import mean from py.statistics` and
      `@export mean`, in V2 and in every block language; quotes only for names V2 can't write.
- [x] **16.2** `examples/` has eleven V2 programs, each with what it prints; it held two Rust files, tools
      of the tests.
- [x] **16.3** DOCS answers two questions: how V2 tells its own lines in a block from the language's (4.1),
      and why a dict's keys print in quotes (3.2).
- [x] **16.4** Less `unsafe` in the Rust code: the system calls behind safe functions in one file
      (`src/sys.rs`), whole parts of the code without any, the allocator's down to what it needs, and
      a reason next to each that stays. What V2 does and how fast it is stay the same.
- [x] **16.5** Blocks read standard input: `input()` and every block language take turns on the same one,
      a terminal, a pipe or a file, each from where the one before stopped.
- [x] **16.6** The recursion limit is a setting, `recursion_limit` in `v2.toml` (10,000 calls without it),
      in a run and in a built program.
- [x] **16.7** Native code that crashes in a copy of the program that `parallel` made is a `ForeignError`
      that `try` catches, and the report of a crash says so.
- [x] **16.8** Readers who hadn't written these changes tried to break each of them: 166 findings, of
      which 151 held; what held is fixed with tests, but for a few that are kept and logged with their
      reasons. Some were older than the phase: a time limit in Python that ended a call to a V2
      function killed Python, and a signal's handler that only printed could hang the program.
- [x] **16.9** v0.3.2 published 2026-12-29: the tag is on `0c9ab27`, its files were built from that
      commit by release.yml. CI's older and slower computers found three more faults before it went
      out: an older Node doesn't tell a block that its last listener for input has gone, a time limit
      in Python hid the input's end, and a program could turn off the terminal's echo before V2 had
      noted that it was on.

## Phase 17: what Phase 16 left (0.3.3, done 2026-12-29)

- [x] **17.1** A JavaScript prompt works in a program that starts in the background and is brought to
      the front with `fg`: what was typed showed twice, and the shell was left without echo.
- [x] **17.2** V2's operators work on Python's and Lua's objects, as those languages define them:
      `Decimal("1.10") + 1`, `day + timedelta(days: 1)`, `path / "notes.txt"`, `a < b`, `x in pyset`.
      V2 asks the object's language only where an operator has no meaning of its own, so code on V2's
      values runs as before.
- [x] **17.3** v0.3.3 published 2026-12-29: the tag is on `5e7daf4`, its files were built from that
      commit by release.yml. Reviews found more ways in which a JavaScript block left the terminal
      without echo or in raw mode, some of them in 0.3.2 too, fixed before it went out (`24bc749`,
      `23b3245`, `dcdab66`). The notes' examples and fixes were tried on 0.3.2 and on this build,
      all but pandas: three sentences were made exact.

## Open

- **5.1's collector counts values, not memory**, and knows a handle it has counted by its address.
  It needs a design choice: every fix found so far has a cost (held memory, collection storms, or
  new pacing for string-heavy code).
  - When a cycle is collected can differ from run to run. This shows only in programs that print
    when objects are released.
  - A first run that makes thousands of objects with functions, each with a big text of its own,
    keeps them until they are 100,000 values: 9,000 objects with 100 KB each, 0.9 GB. A built
    program collects after 64 MB more.
  - Small objects made over one big text that a running function holds bring a collection each. Two
    tries to end that on 2026-12-27 let memory grow in other programs, so both are out again.
- **Memory:**
  - what small values had serves values of another size once a chunk of 64 KB is free again, so one
    small text kept in each chunk keeps them all: a program that keeps one in a hundred through
    twelve phases takes 53 MB in a run and 120 built (23 and 33 in 0.3.0-alpha.2);
  - a built program collects cycles after 64 MB more, also when they hold only texts;
  - in a run a text of 16 KB or more that is also a dict's key is in memory twice.
- **Speed gaps:**
  - built programs that make functions all the time take 4.7 times Node's time (`closures`), and
    trees of small dicts 1.7 times;
  - a first run takes 2.1 times Node's time at the median, 25 at worst (closures);
  - a built program's call into a compiled block or an `extern` takes 1 µs when a list or dict goes
    with it, a run's 0.3, as those cross as bytes to the runtime that a program with blocks carries.
- **Small things**, found while the notes of 0.3.0 and 0.3.1 were checked and in 15.3, most of them
  as old as alpha.2:
  - hints that are missing or too general: where a null came from, at `x.name` and at a write
    (`x[0] = 1`); `for x in xs => {`, told at the end of the file; `func f(a) (int, error) {`;
    `a ++ b`, told `x += 1`; `throw "bad" if x`; `RangeError` as a name; `let {name, age} = user`;
    `int(x)` of a null; a function's own `{`, missing after `=>` in a call, told at the call's end;
  - `if a && x => 1 {`, which is always true, is no error (`if x => 1 {` is);
  - an async `process.on("exit", …)` handler that fails leaves exit code 0 (Node's is 1);
  - a hook of Lua's `debug.sethook` that raises, as a limit of instructions does, ends Lua when it
    comes while the block prints or calls V2;
  - a panic in a file of an own crate is told at the block's first line;
  - `extern` can't read a callback that the newest man pages write `typeof(…) *` (`qsort`, `bsearch`,
    `pthread_create`: 24 of the 1,637 prototypes in sections 2 and 3), nor the
    types `long double`, `wint_t`, `pthread_t` and `va_list`;
  - `range`'s step, `to_json`'s indent and `parallel`'s workers don't say `div(a, b)` for a float;
  - a file of the build cache that kept its size but lost its second half to zeros isn't noticed, nor
    a cut-short header that `extern` keeps;
  - `umask 0777` leaves V2's temporary folder behind, and `~/.v2` with no rights;
  - Ctrl+Z in the moment before Python's `getpass` asks leaves the terminal without echo while the
    program is stopped (seen only under a heavy load);
  - on PyPy a wrong name imported from a module that is built in gets a false hint, and a time limit whose handler raises can
    lose a piece of the input: PyPy runs handlers between any two steps.
- **Undecided:** folding the walker into the VM.

## Plans

Talked over on 2026-12-17. None of this is in the code or DOCS; each starts with a prototype in
`proto/` and a design I approve.

- **V2 compiles languages that only have an interpreter:** plug a language's interpreter into V2
  and `v2 build` turns its programs into machine code by specializing the interpreter to them
  (the first Futamura projection, as PyPy, Truffle and weval do). Not for interpreters written in
  V2: I said no to that on 2026-12-22, as bloat that few programs would use.
- **Packed programs for older systems** (12.5: a program packed on a new system needs that
  system's glibc or newer): I have my own plan for this one, so nothing is done on it until I say.
- **One compiled program for every system,** other languages inside it (Cosmopolitan's APE was
  the 8.4 try, removed in 10.7).
- **Self-hosting:** V2 written in V2.
- **ARM, and systems other than Linux.**
