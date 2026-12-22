# V2 Roadmap

The build plan, and the one place that says where V2 is. [DOCS.md](DOCS.md) says what V2 does,
[INTERNALS.md](INTERNALS.md) how, and this file in what order and what's done. Each step's details
(what was built, what reviews found, the numbers) are in its commit message: `git log`.

## Where we are

| | |
| --- | --- |
| **Current phase** | Phase 13, speed (started 2026-12-22) |
| **Next task** | 13.1, then the steps in order; Phase 14 and the 0.3.0 release come after |
| **Released** | v0.3.0-alpha.2 (2026-12-22, a pre-release: Phases 11 and 12). v0.3.0-alpha.1 (2026-12-18, a pre-release: 10.7 and 10.8). v0.2.0 (2026-12-16, Linux; the first with `v2 build`). v0.1.0 (2026-12-08) |
| **Last update** | 2026-12-22 |

## What V2 is made of

- **The host language** (`src/syntax`, `src/runtime`): lexer, parser, resolver and static checks,
  the values, the builtins and the modules.
- **Three ways to run a program:**
  - interpreted: a tree walker plus a bytecode VM for functions and loops (INTERNALS 5.12);
  - JIT: copy-and-patch machine code for the VM's code on x86-64 (5.13);
  - compiled: `v2 build` turns a script into C linked with its own C runtime, `v2rt` (ch. 23);
    a script with blocks carries V2's runtime, which runs them (23.6; so far blocks of worker
    and run languages, and imports from blocks and packages).
  - From its second run, `v2 app.v2` runs a block-free script that took 50 ms or more as its
    built program (23.5).
- **How other languages get in:**
  - `@py`, `@js`, `@ts` and `@lua` blocks run in worker processes over VEP/1 (ch. 8, 9);
  - `@c`, `@cpp`, `@rust`, `@zig` and `@go` blocks are compiled and loaded into the process (ch. 15);
  - `@ruby`, `@java` and `@cs` are run languages (17);
  - custom languages, `run` and `adapter` (17);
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
  engines, the conformance kit (`examples/vep_check.rs`). Pull request #2 by IgorCielniak built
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

## Phase 10: finish V2 (done 2026-12-17)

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

Planned 2026-12-19 (`proto/syntax-review.md`, my picks 1, 2, 4, 5, 6, 9 and 10): one way to write
each thing. An old spelling is an error that names the new one, and nothing else changes: each
step runs every test program with the old binary on the old files and the new binary on the
rewritten ones, and explains each difference.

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
- [x] **11.7** `build:` for compiled custom languages: `lang cx { build: "cc -x c {file} -o {out}" }`
      compiles each block once (cached by its text, the command and `ext`) and runs the program
      as a `run:` block; a failed build is a `BuildError` on the `.v2` line. With both `run:` and
      `build:`, `v2 FILE` uses `run:` (my call: blocks are interpreted when the program is, and
      compiled when it is: `v2 build` uses `build:` once it takes blocks, in Plans).
- [x] **11.8** One `import` in V2 code for files, blocks and packages: `import { a } from stats`,
      `import py.numpy as np`; `@import` stays inside blocks and is a `SyntaxError` in V2 code.

## Phase 12: built programs carry their languages

My rule (2026-12-19): blocks are interpreted when the V2 program is interpreted and compiled
when it is compiled; a language that only has an interpreter goes into the executable with only
what the program uses. The design and its measurements are in `proto/built-languages/design.md`;
I said yes to 12.1-12.4. `v2 FILE` doesn't change, and a program without blocks builds as before.

- [x] **12.1** `v2 build` takes blocks. The V2 code is compiled to C as before, into a shared
      object; the executable is the V2 runtime with that object and the sources after it, and
      the runtime does what blocks need through one API. Checked built against run on the tests
      that `V2_TEST_BUILD` skips today.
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
- [x] **12.4** The packed files compressed (LZ4, my own code): Python's 11.2 to 5.5 MB, Node's 130 to
      55 MB. The first start of a program with Node takes 196 ms instead of 168, later ones the same.
- [x] v0.3.0-alpha.2 published 2026-12-22 as a pre-release of Phases 11 and 12: the tag is on
      `afb329c` (CI green), its files were built from that commit by release.yml. Fixed after it: a
      worker's last second doesn't count its waits for a CPU, a caught write error to stdout isn't
      reported again, `@py` values whose class can't be hashed, and builds at once that add to one
      packlist.

## Speed

The table (ms, medians of `bench/compare.py` on my machine with the v0.2.0 code, 2026-12-16):

| | `v2` | built | Python 3.14 | Node 24 | C -O2 |
| --- | ---: | ---: | ---: | ---: | ---: |
| fib | 9.0 | 8.3 | 163 | 31 | 2.5 |
| loop | 3.7 | 2.8 | 447 | 23 | 4.8 |
| while | 3.9 | 3.3 | 697 | 23 | 4.7 |
| primes | 13 | 4.8 | 96 | 19 | 4.7 |
| floats | 5.7 | 4.8 | 294 | 21 | 4.9 |
| calls | 69 | 69 | 132 | 17 | |
| closures | 61 | 60 | 93 | 27 | |
| lists | 48 | 47 | 80 | 62 | |
| dicts | 63 | 62 | 76 | 24 | |
| strings | 98 | 95 | 280 | 52 | |
| errors | 35 | 34 | 223 | 91 | |
| text | 103 | 101 | 117 | 67 | |
| jsonio | 84 | 83 | 61 | 45 | |

Since 10.2:
- A block-free script that runs 50 ms or more matches the "built" column from its second run.
- Scripts with blocks, and a script's first run, run on the interpreter with machine code
  (2026-12-16, no C compiler on PATH): fib 102, loop 94, while 147, primes 13, floats 228,
  calls 146, closures 161, lists 76, dicts 107, strings 115, errors 148, text 170, jsonio 89.
- primes is the one row that changed since Phase 9's table (5.6 ms then): it runs under 50 ms,
  so it stays on the interpreter, where the native tier used to compile it.

## Phase 13: speed

My call, 2026-12-22: V2 gets as fast as it can be before 0.3.0. Measured on 24 programs
(`bench/` and sixteen everyday ones), median wall times. At the start a first run
was slower than Python on 18 of the 24 and a built program on 6; a built program took 1.8 times
Node's time at the median, 6.1 times at the worst.

Goals: no program slower than Python, first run or built, and built programs within 1.5 times
Node's time at the median. A step is kept only when its numbers beat run-to-run noise and
nothing a program prints changes (`bench/diff.py` against the binary from before the phase).

- [ ] **13.1** Built programs, calls: methods and builtins take plain arguments without building
      the method's name for an error or a list of missing arguments; the same for functions.
- [ ] **13.2** Built programs, lists and dicts: `xs[i]`, `d.key` and `d[k]` read and written in
      place, without a call for the common kinds.
- [ ] **13.3** Built programs, number code: a `throw`, a list or a call in a loop no longer sends
      the whole function to the general code.
- [ ] **13.4** First runs: machine code for indexing, members, method calls, builtins and
      `for x in xs`, which go through the VM one by one today and keep whole loops off the JIT.
- [ ] **13.5** Strings, JSON and memory: what the profile still shows after 13.1-13.4.
- [ ] **13.6** Start-up, and calls into other languages.

## Phase 14: finish 0.3.0

- [ ] **14.1** A last check of everything: a review of Phase 13's code, run against built, CI.
- [ ] **14.2** README, DOCS, INTERNALS, this file and `llms.txt` read through and corrected.
- [ ] **14.3** Bloat out: code nothing uses, doubled helpers, tests that check the same thing.
- [ ] **14.4** The 0.3.0 release.

## Open

- **5.1's collector paces by address**, so when a cycle is collected can differ from run to run.
  This shows only in programs that print when objects are released. It needs a design choice:
  every fix found so far has a cost (held memory, collection storms, or new pacing for
  string-heavy code).
- **Speed gaps:**
  - JSON in and out is 1.3 times slower than Python;
  - Node is faster on calls, dicts, strings and text;
  - built `fib` is 3 times C's time;
  - 7.4's goal of 1.3x on method-heavy code wasn't met (the runtime's own work).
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
