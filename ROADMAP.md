# V2 Roadmap

The build plan, and the one place that says where V2 is. [DOCS.md](DOCS.md) says what V2 does,
[INTERNALS.md](INTERNALS.md) how, and this file in what order and what's done. Each step's details
(what was built, what reviews found, the numbers) are in its commit message: `git log`.

## Where we are

| | |
| --- | --- |
| **Current phase** | Phase 10, finishing V2: 10.1-10.5 done, 10.6 under way |
| **Next task** | Publishing v0.2.0 (the draft is ready: my OK) |
| **Released** | v0.1.0 (2026-12-08, Linux). v0.2.0 is a draft from before `v2 build`: the next release replaces it |
| **Last update** | 2026-12-16 |

## What V2 is made of

- **The host language** (`src/syntax`, `src/runtime`): lexer, parser, resolver and static checks,
  the values, the builtins and the modules.
- **Three ways to run a program:**
  - interpreted: a tree walker plus a bytecode VM for functions and loops (INTERNALS 5.12);
  - JIT: copy-and-patch machine code for the VM's code on x86-64 (5.13);
  - compiled: `v2 build` turns a script without blocks into C linked with its own C runtime,
    `v2rt` (ch. 23), and `--ape` makes one file for several systems with Cosmopolitan.
  - From its second run, `v2 app.v2` runs a block-free script that took 50 ms or more as its
    built program (23.5).
- **How other languages get in:**
  - `@py`, `@js`, `@ts` and `@lua` blocks run in worker processes over VEP/1 (ch. 8, 9);
  - `@c`, `@cpp`, `@rust`, `@zig` and `@go` blocks are compiled and loaded into the process (ch. 15);
  - `@ruby`, `@java` and `@cs` are run engines (17);
  - custom engines, `run` and `bridged` (17);
  - `extern` for native libraries (16);
  - `@export`/`@import`, handles and callbacks across all of them (11, 13).
- **Linux only** (since 2026-12-07; the code since 10.3). v0.1.0-alpha.2 was the last build for
  Windows and macOS.

## Rules

1. A box is checked only when its tests pass: `cargo test`, clippy clean, the `.v2` tests built
   (`V2_TEST_BUILD=1`) and as cached programs (`V2_TEST_BUILT_RUN=now`), then CI green.
2. Phases go in order. Nothing from a later phase is stubbed in early.
3. The docs are the spec. If code and docs disagree, one of them is fixed on purpose, in the same
   change.
4. Every fixed bug gets a test that fails without the fix.
5. Keep "Where we are" and the current phase's boxes current.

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
- **Phase 8, `v2 build`:** a plain V2 program as one native file, or with `--ape` as an Actually
  Portable Executable.
- **Phase 9, speed** (2026-12-09):
  - JSON straight between values and text;
  - typed C for number code in built programs;
  - block-free scripts run as their built programs;
  - `parallel(items, f)` on forked copies;
  - a native tier for hot number code, later removed in 10.2.

## Phase 10: finish V2 (current)

Planned 2026-12-15: trim what doesn't pull its weight, fix the known bugs, cut the docs to what
helps, then a release. The plan: three ways to run a program (interpreted, JIT, compiled) and
Linux only.

- [x] **10.1** Stale help and docs lines (`v2 --help` said `cache clean` wasn't built; doctor's
      description); `bench/callgrind.sh` removed.
- [x] **10.2** The native tier removed; machine code stays, as it measured 1.6 to 3.7 times faster
      than the VM on number code. Hot number code in scripts with blocks, and in first runs, is
      now machine code (fib 9.5 ms with the native tier, about 100 ms now; Python 163).
- [x] **10.3** Windows and macOS code removed from `src`, with the PowerShell installer and the
      tests that ran only there: 7,255 lines out. `--ape` stays.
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
- [ ] **10.6** A final review, then release prep.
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
  - Release prep:
  - the version in Cargo.toml and install.sh;
  - release notes with a "Removed" section;
  - CI green on the commit that gets the tag.
  - Tagging and publishing wait for my OK.

## Speed

Phase 9's table (ms, medians of `bench/compare.py` on my machine, 2026-12-09):

| | `v2` | built | Python 3.14 | Node 24 | C -O2 |
| --- | ---: | ---: | ---: | ---: | ---: |
| fib | 9.3 | 8.4 | 155 | 32 | 2.5 |
| loop | 3.6 | 2.9 | 431 | 23 | 4.8 |
| while | 3.5 | 3.2 | 664 | 23 | 4.9 |
| primes | 5.6 | 5.0 | 95 | 19 | 4.7 |
| floats | 5.6 | 5.1 | 284 | 20 | 4.7 |
| calls | 68 | 66 | 132 | 18 | |
| closures | 60 | 59 | 95 | 24 | |
| lists | 49 | 47 | 76 | 61 | |
| dicts | 61 | 60 | 72 | 23 | |
| strings | 94 | 93 | 285 | 52 | |
| errors | 34 | 33 | 222 | 93 | |
| text | 101 | 100 | 115 | 66 | |
| jsonio | 87 | 84 | 65 | 48 | |

Since 10.2:
- A block-free script that runs 50 ms or more matches the "built" column from its second run.
- Scripts with blocks, and a script's first run, run on the interpreter with machine code
  (2026-12-16, no C compiler on PATH): fib 102, loop 94, while 147, primes 13, floats 228,
  calls 146, closures 161, lists 76, dicts 107, strings 115, errors 148, text 170, jsonio 89.
- 10.6 measures the table again on a quiet machine.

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
- **`len(s)` counts a string's characters each time** (UTF-8), so a loop that tests the length of a
  growing string is quadratic: 400,000 characters in 0.48 s, twice as many in four times that.
- **Rust's float parser caps a written exponent near ±65,536**: `float("1" + a million zeros +
  "e-1000000")` is `inf` in `v2` and `1.0` built. Only digits that long show it.
- **Undecided:** self-hosting and an APE of V2 itself; folding the walker into the VM.

## Release checklist (v0.2.0)

- [x] Version in Cargo.toml and install.sh (release.yml checks both): 0.2.0
- [x] CI green on the commit to tag (`7976df1`); the draft's files built from it by release.yml
- [x] Notes: what's new since v0.1.0, fixed, security, and what was removed
- [x] The old v0.2.0 draft replaced (retargeted to `7976df1`, new files and notes)
- [ ] Publish (which makes the tag `v0.2.0`): my OK
