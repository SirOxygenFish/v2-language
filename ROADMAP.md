# V2 Roadmap

The build plan for the rebooted V2, and the one place that says **where we are**.
[DOCS.md](DOCS.md) says *what* V2 does, [INTERNALS.md](INTERNALS.md) says *how*, and this file
says *in what order* and *what's done*.

## Where we are

| | |
| --- | --- |
| **Current phase** | Phases 2-9 are done (9: speed, and `parallel`); v0.1.0 is out (Linux), v0.2.0 is a draft for me to publish; `v2 build`, Phase 9 and `parallel` are in no release yet |
| **Next task** | My choice: a release with what Phases 8 and 9 added, or the design pass for self-hosting (Later) |
| **Last update** | 2026-12-09: 9.8 done, `parallel(items, f)` on forked copies; Phase 9 done (progress log) |

## Rules

1. **A box is checked only when its tests pass.** No "it should work". Run it, see it pass, then
   check the box.
2. **Phases go in order.** A phase is done when its tests pass on Windows and Linux, and on the
   whole CI matrix (§22.5) once CI runs.
   Nothing from a later phase is stubbed in early: a builtin that doesn't exist yet is a
   `NameError`, an engine that isn't registered yet is `EngineUnknown`. The registry holds py, js
   and ts in Phase 1 (so `@c` is `EngineUnknown` there); c, cpp and rust join in Phase 2 with
   their toolchains, and custom engines and the built-in run engines in Phase 3. EngineUnknown's
   list of known engines names only the registered ones (a tag of a later phase says it isn't in
   this version yet, §7.3), and its `declare it in [engines.<tag>] in v2.toml, or with
   define_engine` hint comes with custom engines. The only placeholders: a
   block of a registered engine, `@import` and `extern` raise `Error: … isn't in this version of
   V2 yet` until their milestone, and `v2 cache clean` prints "not implemented yet" until 2.3.
3. **The docs are the spec.** If code and docs disagree, decide which one is wrong and fix it on
   purpose, in the same change. Never let them drift.
4. **Every fixed bug gets a test** before its box goes back to checked.
5. **Keep this file current:** update "Where we are" and the progress log at the end of every
   work session.

Legend: `[ ]` not started · `[~]` in progress · `[x]` done (tests pass) · `Rnn` = regression
test from INTERNALS 22.4 · `§n.m` = INTERNALS section · "ch. 21 rows" = the failure-mode matrix
rows for that area, each of which needs a test.

---

## Phase 0: Host core

The small V2 language on its own, without any foreign engines. At the end, every example in
DOCS chapter 3 (as it was then) runs, and a block like `@py { }` fails cleanly (`EngineUnknown`
until 1.1 registered py, the placeholder of rule 2 since).

- [x] **0.1 Project skeleton:** the crate (`[workspace] exclude = ["old"]`), the §1.4
      dependencies (the vendored libffi builds under MSVC), the §1.2 module tree, the §1.3
      threads, the §19.1 argument grammar, the `tests/run.rs` harness (§22.2)
  - [~] CI on GitHub Actions (§22.5): written, runs once the branch is pushed; Phase 1's
        Python and Node columns, `V2_TEST_REQUIRE` and the minimum-versions job are in, the
        C/C++ and Rust columns come with Phase 2
- [x] **0.2 Walking skeleton:** source map, spans and diagnostics (§2.1, §2.2, §2.4, §2.5);
      `print("hi")` end to end
- [x] **0.3 Lexer:** tokens, numbers, strings, bytes, f-strings, comments (§3.1–3.5)
- [x] **0.4 Block scanning and directives:** `UnitLoc`, block heads, fences, scan profiles,
      `@export`/`@import` extraction and dedent, `extern` bodies (§2.3, §3.6–3.9, §4.4)
- [x] **0.5 Parser, AST and static checks** (§4.1–4.5), with `ffi/cdecl`, which the parser
      needs for `extern` (§16.3, §16.4)
- [x] **0.6 Values and operators:** values, equality, arithmetic, indexing, optional chains,
      the methods of str, list, dict and bytes (§5.1–5.5, §5.11; 0.11 adds `split()`,
      `push(...items)` and `sort(key, reverse)`)
- [x] **0.7 Variables, functions, control flow, errors** (§5.6–5.9)
- [x] **0.8 Modules:** `import "./x.v2" as m` and the import graph (§6.1, §6.4)
- [x] **0.9 Builtins and JSON:** every engine-free builtin DOCS 3.11 had then (0.11 adds the rest), `codec/json` plain mode
      (§5.10, §10.1, §10.2)
- [x] **0.10 Config, CLI and exit paths:** `v2.toml` and `V2_ENGINE_<TAG>` (ch. 18),
      `v2 check FILE` (§19.3), the shutdown paths and exit codes (§6.5, §19.1)

**Phase 0 complete when:** all of `tests/host`, the unit tests, R07, R09, R28, R39 (host part),
R45, R48 (host part), R49, the ch. 21 Host rows and Setup's config-file row pass — **done
2026-10-02**: every listed test and ch. 21 row has a test, every DOCS chapter 3 example was run
against the binary, and the suite passes on Windows and Linux (macOS untested until CI runs).

- [x] **0.11 Small standard library** (added 2026-10-24, after Phase 0 closed; built first in
      Phase 1): `exec`, `script_dir`, `exists`, `list_dir`, `make_dir`, `remove_file`,
      `write_file(…, append:)`, `sleep`, `time`, `min`, `max`, `sum`, `abs`, `round`, `div`,
      `assert` (the `AssertionError` kind), `print(…, stderr:)`; `sort(key, reverse)`, `split()`
      on whitespace, `push(...items)` (DOCS 3.5, 3.6, 3.11; §5.9–5.11). `exec` finds `argv[0]`
      like an engine command (§7.5) and runs on `engines/process` (§8.3)
  - **Done when:** every new builtin and method has `tests/host` cases, its errors included, on
    Windows and Linux; the ch. 21 Host row for a failed `print(stderr: true)` has a test; the
    DOCS chapter 3 examples run against the binary — **passed 2026-10-24** (Windows and Linux)

---

## Phase 1: Python, JavaScript, TypeScript

The polyglot core: worker processes, the VEP/1 protocol, `@export`/`@import`, packages, handles,
callbacks and errors that cross languages.

### 1.0 Child processes and the watchdog
- [x] `engines/process`: child rules (own session on Unix with `PR_SET_PDEATHSIG` on Linux;
      `CREATE_SUSPENDED` + process group + kill-on-close Job Object on Windows), `kill_tree`,
      exit observed without reaping, reaping, `run_captured` with concurrent pipes (§8.3)
- [x] The watchdog: timer stack with pause/resume, timers that kill a child's tree, every
      running child killed on the interrupt path (§1.3, §6.5, §8.5)
- **Done when:** the `engines/process` unit tests (§22.3) pass on Windows and Linux and the
  exit-path tests still pass — **passed 2026-10-02**

### 1.1 Engine registry and toolchain discovery
- [x] `EngineSpec`, the py/js/ts table, aliases, runtime tag resolution with did-you-mean
      (§7.1–7.3); blocks resolve their tag through the registry (EngineUnknown /
      EngineNotFound, exit 3 when uncaught: R48's EngineNotFound part)
- [x] Finding executables: PATH walk without relative entries, `PATHEXT`, Windows Store python
      stub, `py -3`; configured `command`, `[python] venv` and `V2_ENGINE_<TAG>` (§7.5, §7.6,
      §18.2, §18.4)
- [x] Version probes and the probe cache `~/.v2/cache/toolchains.json` (§7.7); `EngineNotFound`
      messages (§7.8)
- [x] `engine_available(tag)` (§7.3); harness `requires:` headers and SKIP (§22.2)
- [x] `v2 doctor` table (§19.2)
- **Done when:** R41 and the `engines/spec`, `engines/registry` and `engines/resolve` unit tests
  (§22.3) pass, except their c/cpp/rust rows and `cl` cases (2.3, 2.5) and their custom-engine
  table, run-engine rows and run-engine lookup cases (Phase 3); `v2 doctor`
  shows py/js/ts on this PC — **passed 2026-10-02** (Windows and Linux; doctor
  here: py 3.11.6, js and ts on Node 24.11.1 with built-in type stripping, the WindowsApps
  `python3.exe` skipped as the Microsoft Store placeholder)

### 1.2 The VEP/1 wire
- [x] Framing: NDJSON, 64 MiB limit both ways, pre-`hello` noise, one `\r` dropped (§9.1, §9.3)
- [x] Frame types and their checks, `ProtocolError` for every fatal case (§9.2–9.6, §9.11)
- [x] Codec VEP mode: numbers, `$v2` tags, base64, depth and cycle checks (§10.1–10.5)
- [x] Host `HandleRef`, release queue and the callable table (§11.2, §11.8)

### 1.3 Sessions
- [x] Session state machine, spawn, env (`PYTHONUTF8`), cwd (§8.1–8.3); starting a session at
      first use comes with blocks (1.4)
- [x] Handshake (§8.4); the re-entrant request loop with depth limit 64 (§9.7); when a worker may
      call V2, host side (§9.8); `release`/`bye` (§9.10)
- [x] Call and startup timers, paused during reverse calls (§8.5)
- [x] Crash detection → EngineCrashed; shutdown with `bye`, grace, kill (§8.6, §8.7)
- [x] Private run directory: create, owner-only permissions, removed by main and by the
      interrupt path (§20.3); 1.4 tests every exit path once adapters fill it
- **Done when (1.2 + 1.3):** the `engines/vep` and `engines/session` protocol tests against the
  scripted adapter, in process and as a real child (§22.3), pass on Windows and Linux —
  **passed 2026-10-02**

### 1.4 Python engine
- [x] `adapters/py.py`: launch, fd rewiring, `out` frames, dispatch loop (§14.1–14.3)
- [x] Reaching a block (its session starts at first use), the `load` frame, Python load:
      module per unit, line offsets, last-expression value (`want_value`), block args (§6.2,
      §6.3, §12.1–12.3)
- [x] Action vs definition blocks: load once, failed loads re-raise (§12.1)
- [x] Python marshaling and the worker handle table (§10.6, §11.1); worker stdio rules (§9.9);
      `init` (§9.3); coroutines awaited on the session's loop (§9.8)
- [x] V2 functions passed into Python (block args) as stubs, and `V2Error` with `type`,
      `message`, `data`, `lang` and `foreign_type` when such a call fails (§11.8, §14.2); errors
      from Python with chained causes as `e.cause` (§9.6)
- **Done when:** R05, R06 (py), R34 and R40 pass; the run dir is removed on every exit path —
  **passed 2026-10-25** (Windows and Linux)

### 1.5 JavaScript and TypeScript engine
- [x] `adapters/js.js`: sync stdin reads, wrapped stdout/console/fs/child_process (§14.4)
- [x] JavaScript load with `vm`, completion value, no `import` statements (§12.4)
- [x] TypeScript via Node's built-in `module.stripTypeScriptTypes` (one Node rule for js and ts:
      22.13+, not 23.0 or 23.1; §7.2, §12.5)
- [x] JS marshaling (§10.7); Promises awaited only for an outermost request (stack depth 1, §9.8)
- [x] V2 functions passed into JS as stubs and `V2Error`; `Error.cause` as `e.cause` (§9.6,
      §11.8, §14.2)
- **Done when:** R06 (js) and R32 pass — **passed 2026-10-25** (Windows and Linux)

### 1.6 Handles
- [x] Operations (old-style JS constructors called with `new`), iteration (mapping handles like
      dicts) and `to_v2(h)` with its generous conversion (§11.3–11.5)
- [x] Callable handles, identity, invalid uses (§11.6, §11.7)
- [x] Named args → Python kwargs; ArityError for JS (§10.8)
- **Done when:** R04, R15 and R53 pass — **passed 2026-10-25** (Windows and Linux)

### 1.7 Imports, packages and cross-language calls
- [x] Selectors (`@js` and `@ts` match each other), per-file export registry, resolving names
      (ambiguity from declared exports, whatever has loaded), binding (§13.1–13.4)
- [x] Package imports `py.x` / `js.x`, `*`, module handles; ES modules through `require` (§13.5)
- [x] Routes; imports inside blocks (same-engine stubs looked up at call time, constants
      refused); the `v2` selector (§13.6, §13.7)
- [x] Callable handles passed to another engine as `fn` tags, the MarshalError for other
      handles (§11.6–11.8); leaks (§11.9); idle-callback errors (§9.8)
- **Done when:** R08, R10, R12, R13, R14 (first two parts), R18, R19, R26, R27, R38, R43, R44,
  R46, R52, R54 and R55 pass, plus `tests/cross` cases for a callable handle crossing engines and
  a non-callable one refused — **passed 2026-10-25** (Windows and Linux)

### 1.8 Errors and output across languages
- [x] Foreign tracebacks mapped to `.v2` lines and columns (§2.3, §12.6)
- [x] Output order with captured stdout (§9.9)
- **Done when:** R16, R39 (`@py` line part), R14 (V2 error part) and R17 (py/js) pass — **passed 2026-10-25** (Windows and Linux)

### 1.9 Seed test
- [x] Port lines 1–111 of `old/v2/testsuite/test_engines.v2` as
      `tests/engines/py/seed_engines.v2`: `var` → `let`, the probe `try`/`catch` → `// requires: py`,
      `caught.contains(x)` → `x in caught`, `str(e)` → `e.message`; the missing-export check
      (`@import { nonexistent } from @py`) asserts `e.type == "ImportError"` and §13.3 step 6's
      message. No other old file is ported
- **Done when:** the seed passes — **passed 2026-10-25** (Windows and Linux)

### 1.10 Phase 1 test sweep
- [x] R01, R02, R03, R11, R29, R30, R31, R33, R42, and every R of 1.4–1.9 again
- [x] ch. 21 rows for bridged engines: Setup, Blocks and imports, Calls and values

**Phase 1 complete when:** `tests/engines/{py,js,ts}`, `tests/cross`, `tests/imports`, the seed
and protocol tests, and every R listed in 1.1–1.10 pass. — **complete 2026-10-25** on Windows and Linux (CI has not run
yet: nothing is pushed; macOS untested).

I reopened Phase 1 on 2026-10-30, before Phase 2, for how languages live in memory and how
fast V2 runs.

### 1.11 Language lifetime
- [x] `Callable::Waiting`: a reference that exists before its process does (§5.1, §12.7)
- [x] The waiting line: `UnitState::Waiting`, one line in program order, first need runs it,
      failures, `xdepth` around each place (§12.7)
- [x] Which `@import`s are eligible: the per-file use walk (§13.4, §6.2)
- [x] `@import { * }` removed everywhere, `Slot.star` and the adapters' `"*"` paths with it (§4.5,
      §5.6, §13.5)
- **Done when:** R60–R64 and every existing test pass, and DOCS 5's example behaves as written —
  **passed 2026-10-30** (Windows and Linux)

### 1.12 Parking and startup
- [x] Parking: idle tracking and `K32EmptyWorkingSet` on the Job's processes (§8.8)
- [x] `NtResumeProcess` instead of the Toolhelp snapshot (§8.3)
- [x] The Store placeholder remembered in `toolchains.json` (§7.7)
- [x] Node's first context: lazy globals forwarded, not copied (§12.4)
- **Done when:** R65 and R67 pass, and first-block times are recorded against 190 ms (Python)
  and 93 ms (Node) — **passed 2026-10-30**: 79 ms and 42 ms (Windows and Linux; parking is Windows
  only)

### 1.13 Variable slots
- [x] `syntax/resolve`: layouts and name positions, frame elision (§5.6)
- [x] `Frame` by position, by-name fallback for reads and writes (§5.6)
- [x] `eval` and `exec` slimmed: cold arms split, int fast path, direct argument binding
- **Done when:** R66 and every existing test pass unchanged, and `fib(32)` and the 10M loop are
  recorded against 3.5 s and 3.2 s — **passed 2026-10-30**: 1.23 s and 1.15 s on Windows, 1.11 s and
  1.13 s on Linux. About 3x faster; the estimate of 5-10x was not reached

### 1.14 The `.v2` test-and-fix loop
- [x] `tests/sweep/`, one folder per DOCS area, expected output taken from DOCS (§22.1)
- [x] Every mismatch fixed at its root, with a regression test (rules 3 and 4)
- [~] Reviewers' hostile programs against a snapshot binary, until two rounds in a row find nothing:
      18 rounds and a phase audit ran, and every one found something; I closed 1.14 after
      round 18
- **Done when:** both rounds are clean on Windows and Linux. Compiled blocks, `extern`, run engines
  and custom engines aren't built yet, so they aren't covered — **closed 2026-11-10**
  (Windows and Linux green; the two clean rounds were not reached)

### 1.15 Interpreter speed
Started 2026-11-19, before the next phase designs a compiler: the tree-walking
interpreter as fast as it goes, behavior unchanged (§5.6, §5.7).
- [x] `bench/`: nine interpreter benchmarks and the engine ones, `measure.py` (wall time) and
      `callgrind.sh` (instruction counts); the baseline is a9e3c9f
- [x] Frames reused (a pool; a loop body nothing can keep shares one frame across iterations),
      arguments bound without the binder when nothing can go wrong (V2 functions, callbacks,
      builtins, methods, `print`), ints read in place, guard clauses and tail returns without
      `Flow::Return`, method lookups cached, anonymous functions' names and method names for
      messages made only when needed, ints written as text without the formatting machinery
- [x] Measured and dropped: inline scalar clones and drops, `codegen-units = 1`, fat LTO (2-8%
      fewer instructions, no wall-time gain), `panic = "abort"` (it would change the 101 exit), a
      16-byte `Value` and slots without `RefCell` (≤ 4% estimated, not worth the risk); a faster
      allocator and PGO not tried (a new dependency or a build step each)
- **Done when:** every test passes on Windows, Linux and macOS, the baseline and new binaries agree
  byte for byte on every test file and on generated programs, and peak memory doesn't rise —
  **passed 2026-11-19**: 14,002 of 14,006 test files and generated programs alike (the other 4
  differ by pids, temp paths and pool scheduling only; 4 programs that grow a string or list past
  1.5 GB stop at the same allocation in both), peak memory the same. A review found four places
  where the order of releases or the collector's pacing had changed (a shared loop frame counted
  as no frame made, its values released before a pending recheck, a loop variable released before
  the frame's other values, a failed named call's arguments): all match the baseline now, with
  tests (tests/engines/py/release_order, collector_pacing, collector_no_iteration). A fifth, the
  stack guard's depth for pathological nesting, moved a few percent either way with Rust's frame
  sizes (same error, §5.9). Release, Linux (the lower median of two rounds of 5), before → after,
  and Python 3.12: `fib(32)` 912 → 494 ms (Python 191), a 10M `for` 592 → 258 (486), a 10M
  `while` 713 → 197 (666), calls 438 → 220, closures 357 → 247, lists 283 → 157, dicts 248 → 163,
  strings 276 → 166, try/catch 612 → 327. Windows (medians): 1193 → 511 ms (Python 3.11: 258),
  890 → 285 (504), 804 → 225 (764), 624 → 247, 567 → 350, 389 → 194, 350 → 209, 419 → 254,
  789 → 373. macOS (Apple M4, after; Python 3.14): 265 ms (158), 165 (396), 163 (550).
  Function calls stay about 1.7-2.6× slower than Python's, loops are 1.8-3.6× faster; going
  further needs a compiler (the next phase)

---

## Release gate (before Phase 2)

Decided 2026-11-10: Phases 0-1 go public as a pre-release before Phase 2 starts,
so CI, the minimum versions and macOS are proven on what exists.

- [x] `s += piece` appends in place when V2 holds the string alone, and `dict.remove` doesn't shift
      every later entry: both stay as the docs say, only no longer quadratic (DOCS 3.3, 3.6). Release:
      100,000 appends 9.8 s to 0.02 s, removing 100,000 keys 14.2 s to 0.13 s
- [x] Every runnable DOCS example of Phases 0-1 runs as a test, with fixtures: 25 of DOCS.md's 41
      and README's run (run.rs `docs_examples_run_as_documented`, tests/docs/), `skip.txt` says why
      the other 17 don't
- [x] CI green on Windows and Linux, the minimum versions (Python 3.10, Node 22.13) included, with
      `V2_TEST_REQUIRE=py,js,ts` (run #3, 2026-11-11); macOS on my Mac Mini (macOS 26.5, Apple
      Silicon, Python 3.14, Node 22.23): all green
- [x] A short `README.md`; DOCS and INTERNALS say plainly which chapters aren't built yet
- [x] VEP/1 reserves room for zero-copy data: `init` carries the host's caps, and the `buffer` cap
      and `$v2` tag names are reserved, nothing more (§9.3, §10.3)
- [x] 2026-11-12: `old/` removed, `v2-reboot` merged into `main`, tag
      `v0.1.0-alpha.1` (`v0.1.0` stays for the release after Phase 3), CI green on `main`
- [x] After the gate: `llms.txt`, a condensed spec of a few hundred lines for coding agents, its
      examples run as tests like DOCS's (`docs_examples_run_as_documented`, keys `llms-N`;
      2026-12-01)

---

## Pre-publish (before Phase 2)

The goal (2026-11-14): a friend who opens the repository can read it and succeed without
asking anyone. No bug in a newcomer's first 15 minutes, and docs that answer every question before
it's asked. The release is prepared as a draft first.

- [x] README.md for a newcomer: what V2 is in three lines, what it needs, install per OS, a
      quickstart of four examples that run as written (plain V2, Python, JavaScript, a program of
      your own; tests/docs), a Python/JavaScript-to-V2 table, packages, troubleshooting, FAQ,
      known limitations, uninstall, the alpha label
- [x] Prebuilt binaries for Windows, Linux and macOS from CI (`release.yml`, §22.6), with
      `install.sh` and `install.ps1` one-liners; nobody needs Rust. The published
      `v0.1.0-alpha.2` installs with them on all three (2026-11-19)
- [x] `v2 doctor` says what is missing, how to install it, and what is ready; every first-run
      error says what to do next: a missing script or a folder (§19.1), a file that isn't UTF-8
      (§3.1), a Python or JavaScript file given to V2, an engine not found or too old (§7.8), a
      tag of a later phase (§7.3), Python and JavaScript habits (§2.4, §5.9), a V2 variable named
      in a block (§12.1), a package that isn't installed (§13.5), pasted look-alike characters
- [x] Clean machines follow the README literally: a fresh Linux (a new WSL distro), Windows (a
      fresh profile and PATH; the CI runners), macOS (a temp HOME on my Mac Mini); the
      release workflow's install check on each fresh runner (§22.6). Each newcomer round had a
      new distro and sandbox
- [x] A newcomer test: fresh agents that only get the README install V2, run the quickstart and
      try to break it, round after round; every question they have to ask is a docs bug, every
      crash or cryptic message a code bug, each fixed with a test. Paused after round 16
      (2026-11-15), continued from round 17 (2026-11-16), ended after round 23
      (2026-11-19), when the rounds found only edge cases
- [x] A bug-report issue template and CONTRIBUTING.md
- [x] The release `v0.1.0-alpha.2` (2026-11-19): `v2-reboot` merged into
      `main`, tagged and published as a pre-release (progress log)

---

## Phase 2: Compiled blocks and native libraries

C, C++ and Rust blocks compiled to cached libraries, and `extern` for existing libraries.

**Order** (2026-11-10): 2.2 `extern` first (no toolchain); then 2.1 with 2.3, C blocks on
gcc and clang, with `cl` right after (Windows accepts only `cl`, 7.6); then 2.5 Rust and 2.6; 2.4
C++ last; 2.7.

### 2.1 Process helper
- [x] `engines/runonly` on `engines/process`: what compiled programs use (§17.3 steps 3–5 and
      7): spawn, stdout inherited or captured, 4 KiB stderr tail, timeout, EngineExitError
      (§6.3, §15.5, §17.3); the temp file (steps 1, 2, 6) comes with run engines in Phase 3.
      `Interp::run_program`, shared by run engines and compiled programs; `finish` turns a run
      into its value or error
- **Done when:** its unit tests (statement and expression output, the stderr tail, timeout and
  tree kill, EngineExitError's message and `data`) pass on Windows and Linux — **passed
  2026-12-01** on Linux and in CI on Windows (`engines::runonly::tests`)

### 2.2 Native FFI (`extern`)
- [x] The `extern` statement and library resolution per platform, `SetDllDirectoryW(L"")` on
      Windows (§16.1, §16.2)
- [x] Argument and return conversion with range checks, strings, opaque pointers (§16.5, §16.6)
- [x] libffi call path and lazy native flush (§16.7)
- **Done when:** R23 and R25 pass — **passed 2026-12-01** (`tests/ffi`, run.rs `extern_*`; R24's
  extern cases too, its `@c` ones wait for 2.3)

### 2.3 C blocks
Built on Linux (my rule, 2026-12-01: Windows and macOS come after the phase, in 2.7's platform
step); `@c` there keeps 7.3's later-phase message until then.
- [x] The C toolchain on Linux: gcc/clang (§7.6, §15.7); `[engines.c] command/flags/call_timeout`
      (§18.2); its spec row and `v2 doctor` row (§7.2, §19.2). `cl` on Windows: 2.7
- [x] Pipeline and exports (why `@export { * }` left a function out), signature extraction
      (attributes and calling conventions skipped), generated sources and shims with the `v2.h`
      prelude (`V2_EXPORT`, `V2_EXTERN_C`, `__v2_init`/`free`/`flush`), `#line` mapping (§15.1–15.4).
      Inner imports come with 2.6; until then they say they aren't in this version
- [x] Files next to the script: the `.v2` folder as include directory, relative paths in `flags`,
      local headers in the cache key, the `.v2` folder in the library's dependency search
      (§15.6–15.8, §18.1)
- [x] Program mode (no `@export`): `main` wrapping, run, capture (§15.5)
- [x] Build cache in `~/.v2/cache/build`, looked up before any toolchain, so a hit touches no
      compiler (§15.1, §15.6); `v2 cache clean` empties all of `~/.v2/cache` (the build cache and
      `toolchains.json`) (§19.4)
- [x] Definition blocks wait for their first call (§12.7)
- [x] Loading and binding: evict-and-rebuild only for a damaged library, FFILoadError for a
      missing dependency (§15.8)
- **Done when:** R06 (C), R20, R56 and the `cl` cases of the `engines/resolve` unit tests (§22.3)
  pass — **passed 2026-12-01 on Linux** (`tests/compiled/c`, run.rs R20, R56, `cache clean`); the
  `cl` cases went with 2.7's platform step (dropped 2026-12-07: V2 is Linux only)

### 2.4 C++ blocks
On Linux, like 2.3 and 2.5.
- [x] `std::string`, `extern "C"` shims with `try`/`catch` (§15.3, §15.4)
- **Done when:** R22 passes — **passed 2026-12-01 on Linux** (`tests/compiled/cpp`; R51's and
  R57's C++ parts too)

### 2.5 Rust blocks
On Linux, like 2.3.
- [x] Rust toolchain, on a cache miss only: `rustc -vV`, rustup sysroot pin, target check (§7.6, §15.7);
      `[engines.rust] command/flags/call_timeout` (§18.2); its spec row and `v2 doctor` row
- [x] Signature parser on tokens (lifetimes ignored), `catch_unwind` shims with the Rust `v2`
      module's prelude, `String` returns (§15.3, §15.4); program blocks may define helpers
      without `main` (§15.5)
- **Done when:** R21 passes — **passed 2026-12-01 on Linux** (`tests/compiled/rust`; R51's and
  R57's Rust and C parts too)

### 2.6 Calling other languages from compiled code
On Linux, like 2.3 and 2.5.
- [x] The host API in `v2.h` and the Rust `v2` module: per-import functions, `v2_last_error`
      (§15.4); `host_call` reverse calls (§15.9)
- **Done when:** R50 passes (the DOCS 8.3 example, Rust calling `py.statistics`, among it) —
  **passed 2026-12-01 on Linux** (`tests/compiled/{c,rust}`; DOCS 8.3 runs as a test)

### 2.7 Phase 2 test sweep
On Linux (V2 is Linux only since 2026-12-07).
- [x] R17 (native part), R24, R51, R57 — **pass on Linux** (`cross/order/order_native.v2`, `tests/ffi`,
      `tests/compiled/{c,cpp,rust}`)
- [x] ch. 21 rows: Build, FFI, and the compiled and native parts of Setup, Blocks and imports,
      Calls and values, and Host — **each has a test that passes on Linux** (2026-12-01 sweep)
- Dropped 2026-12-07 (V2 is Linux only): the platform step, which was to bring Windows' `cl` via
  vswhere + vcvars (§7.6, §15.7), macOS's Command Line Tools check and `.dylib` builds, and every
  Phase 2 test on Windows and my Mac

**Phase 2 complete when:** `tests/compiled`, `tests/ffi`, R06 (C), R17 (native part), R20–R25,
R50, R51, R56 and R57 pass.

---

## Phase 3: Custom engines

How any other language gets in.

**Order** (2026-11-10): VEP/1 is frozen, the minimal adapter profile and its conformance
kit come first and are proven by a Lua adapter written only from the spec; the built-in run engines
come after.

- [x] VEP/1 frozen before any third-party adapter is invited: frames, tags, caps and their
      meanings change only in a VEP/2
- [x] The minimal adapter profile: what a bridged adapter must do, with every cap optional
      (modules, handles, kwargs, reverse), and the stdio rules it must keep (§9.9, §14.5, §17.5)
- [x] A conformance kit: a test runner any adapter can be checked with, beside
      `examples/fake_adapter.rs` (§17.6, §22.3)
- [x] A Lua bridged adapter written only from the spec, passing the kit (`examples/lua_adapter.lua`,
      Lua 5.4 and 5.5; `tests/custom/lua`; since 5.8 the built-in `src/adapters/lua.lua` and
      `tests/engines/lua`)

- [x] Custom `[engines.<tag>]` tables in `v2.toml`: spec and tag validation, registration,
      resolving only `command[0]`, `V2_ENGINE_<TAG>` replacing `command[0]`, config errors, one
      doctor row each (§7.3, §7.4, §17.1, §17.2, §18.1–18.5, §19.2). The config unit test that
      declares `ruby` as a custom engine changes when `ruby` becomes built in
- [x] `run` engines on the 2.1 helper plus the temp file (§17.3 steps 1, 2, 6): `{file}`,
      `V2_ARG_*`, CRLF for `.bat`/`.cmd`, tree kill (§17.3, §17.4)
- [x] `bridged` engines through the normal session code, capability checks (§14.5, §17.5)
- [x] `define_engine(…)`: a custom engine declared from a script, through the same validation,
      registered at run time, `base_dir` the caller's folder (§17.1, §17.2, §18.1, §18.4); R59
- [x] `examples/fake_adapter.rs` (§17.6, §22.3)
- [x] Built-in run engines, no `v2.toml` needed: `lua`, `ruby`, `go`, `java`, `zig`, `cs`
      (`csharp`); shells (`bash`, `pwsh`, `cmd`) left out on 2026-11-26, one `define_engine` away; their lookups,
      probes and version patterns, not-found messages, `{file}` in a configured command, and
      `v2 doctor` rows (§7.2, §7.6–7.8, §17.3, §18.2, §19.2); R58
- [x] Tests: R17 (run part), R35, R37, R47; the custom-engine-table and run-engine cases of the
      `engines/spec`, `engines/registry` and `engines/resolve` unit tests (§22.3); the ch. 21 rows
      for run and custom engines

**Phase 3 complete when:** `tests/custom`, R17 (run part), R35, R37, R47, R58 and R59 pass.
**Passed 2026-11-26** on Linux and in CI on Windows, Linux and the minimum versions, and
`examples/vep_check.rs` passes the py, fake and Lua adapters.

---

## Phase 4: Compiled functions (the bytecode VM)

Started 2026-12-03 (I said go): function bodies that need no heap frame run as register code,
behavior unchanged byte for byte (INTERNALS 0.1, 5.12). Linux during the phase.

### 4.1 Design and refactors
- [x] INTERNALS 0.1 ("One semantics"), 5.12, 22.2 (`V2_TEST_NO_VM`); this phase in the ROADMAP
- [x] The walker's helpers reachable from compiled code (none had to move: `interp/compile` and
      `interp/vm` are child modules of `interp`, calling `binary_values`, `hidden_builtin`,
      `call_value` and the rest where they are)
- [x] `bench/diff.py` (two binaries or two modes, byte for byte) and `bench/gen.py` (programs from
      DOCS 3), committed
- **Done when:** tests pass, the pre-VM binary (a42fc4e) agrees on every test file, benchmarks
  unchanged within noise

### 4.2 Spike (go/no-go)
- [x] Ints, names, assignments, operators, `if`, `while`, `for` over ranges, `return`, calls, the
      unwinder, by-name names; the rest still on the walker; `bench/primes.v2`
- **Done when:** fib(32) ≤ 250 ms and the prime count faster than Python 3.14 — else stop and report
- **Passed 2026-12-03:** fib(32) 235 ms (514 before; Python 3.14: 160), the prime count 46 ms (169
  before; Python: 99.5), release build, best of 5

### 4.3 Everything a no-frame function can hold
- [x] Every iterable with kept loop variables, `try`/`catch`/`finally`, f-strings, list and dict
      literals, members, indexing, slices, methods, `?.`, named/default/spread calls, `exit`
- **Done when:** no eligible function under `tests/` and `bench/` is `Unsupported`; all tests pass;
  `bench/diff.py` finds no difference (pre-VM binary against this one, and `V2_TEST_NO_VM` against
  the VM) on every test file and 10,000+ generated programs, release order through `@py` included
- **Done 2026-12-03:** the unit test finds nothing left to the walker but closures' makers and a
  body too big on purpose; 11,000 generated programs (3,000 of them logging Python objects'
  release) and every test file agree both ways; the review's 4 confirmed findings fixed

### 4.4 Speed
- [x] The hot paths specialized; benchmarks against Python 3.14 recorded
- **Done when:** no benchmark slower than before, peak memory not higher
- **Done 2026-12-03** (with 4.5's regions; release, best of 8, interleaved, before → now, Python
  3.14 in brackets): fib 513 → 245 ms (160), primes 168 → 48 (99.5), loop 236 → 182 (492), while
  194 → 141 (698), calls 236 → 180 (146), closures 225 → 212 (81), lists 144 → 126 (81), dicts 166
  → 135 (81), strings 156 → 127 (287), errors 358 → 199 (245). Peak memory the same within 0.2 MB
  (the binary is a little bigger), lists 42.7 → 40.0 MB, a 9,000-deep recursion 16.2 → 12.4 MB.
  Still slower than Python: calls of tiny functions, closures, lists, dicts (their costs are
  hashing, allocation and the collector, not dispatch, as the plan said)

### 4.5 Loop regions
- [x] Loops in walked code (top level included) whose body is eligible compiled with the outer frame
- **Done when:** as 4.3
- **Done 2026-12-03:** every loop in `tests/` and `bench/` that needs no heap frame compiles as a
  region (the unit test); every test file and 8,000 generated programs (2,000 logging Python
  objects' release) agree both ways

---

## Phase 5: Finishing V2 on Linux

Started 2026-12-04 (my answers that day): everything left but the platforms, on Linux. Each
milestone starts with its DOCS and INTERNALS text; what users see goes to me first.

### 5.1 Housekeeping
- [x] The DOCS examples `tests/docs/skip.txt` lists, run by hand where this machine can (numpy,
      pandas, lodash, slugify, SQLite, git, the HTTP server); the rest read through
- [x] A short README: what V2 is, install, the quickstart, packages, the main limits; DOCS for the
      rest
- **Done 2026-12-04:** 12 of the 14 skipped examples run here and print what DOCS says (the
  sqlite version is this machine's); R and the Windows message box were read through. The README
  went from 796 lines to 365: the install scripts' settings, installing by hand and "Coming from
  Python or JavaScript" moved to DOCS 2, Troubleshooting, the FAQ and the full known limitations
  to the appendix; the hints and tests that named those README parts name DOCS now

### 5.2 `#!` lines
- [x] A first line starting with `#!` is skipped, so an executable script runs as `./x.v2` on
      Linux and macOS (§3.2; `host/syntax/shebang*.v2`, a CLI test running `./hello.v2 a b`)

### 5.3 `v2 check` finds undeclared names
- [x] A name no scope, file or builtin declares is a `v2 check` error with its did-you-mean; a run
      is unchanged (a typo in a branch never taken still runs until it is reached)
- **Done 2026-12-04:** `resolve::undeclared`, its text from the run's own code (§19.3); over the
  577 test files it flags only the 17 that raise NameError on purpose. The review (two finders,
  a refuter each) confirmed 6 differences between check's did-you-mean and the run's, all fixed
  with tests: a let's own name, defaults, names around a nested function, a name further on that
  an inner one hides, a variable named like a builtin, ties among names further on (which the
  run picked at random: now declaration order, as §5.9 says). Once per name and line, so
  `nope + nope` is one error

### 5.4 Static members of imported classes
- [x] `C.x`, `C.f(…)` and `C.x = v` on an imported class or function reach the object itself
      (Python, JavaScript, TypeScript; a block's export and a package's), over VEP/1 as it is
- **Done 2026-12-04:** one hidden action `load` per imported name fetches the object (§13.4); custom
  engines keep 11.7's TypeError. The review (two finders, a refuter each) confirmed 6, fixed with
  tests: a method call on a fetched value that is data (a `str` subclass) crashed (exit 101), two
  stubs naming each other overflowed the stack, a thenable or awaitable class was awaited, a
  re-export through another block (a route) and a name rebound to another language's stub weren't
  followed, and a method call didn't follow what a field read did

### 5.5 `extern`: structs, out-parameters, callbacks, variadic functions, `#include`
- [x] Structs by value and by pointer, out-parameters, V2 functions as C callbacks, variadic
      functions, and declarations read from a header (DOCS 12, ch. 16)
- **Done 2026-12-04:** structs as dicts, lists for pointers (copied back unless `const`), typed
  pointers (`p.field`, `p[i]`), callbacks as libffi closures kept for the run, `...` by V2 type,
  `#include` through the `@c` compiler, cached (§16.8-16.11). The review (two finders, a refuter
  each) confirmed 18 of 19, all fixed with tests: a struct without fields by value crashed
  (exit 101); a function in a struct's field or a list's item aborted as the run's first
  callback; lists inside a list became pointers into freed memory; one V2 function got two C
  pointers from two declarations; a struct pointing at itself or at a later one was untyped;
  `const` through a typedef and `const char* out[]` were read wrong; packed, aligned and
  `#pragma pack` layouts and enums past 32 bits or with C23's type were laid out wrong (now
  refused, or sized as C does); a header's `__asm__` symbol on a second declaration
  (`__isoc23_strtol`), `__extension__ typedef` and a header's own `typedef long LONG` were
  missed; `"local.h"` was looked for in the current folder first; a typedef of a refused type
  and a callback's result got the wrong or a late message; a malformed MarshalError. A header's
  names now need `as` (they shadowed names unseen, and `v2 check` couldn't see them)

### 5.6 Compiled blocks: lists, dicts and callbacks as parameters; Cargo crates
- [x] Lists, dicts and callbacks as direct parameters of compiled functions; Cargo crates in
      `@rust` blocks (DOCS 11.7, ch. 15)
- **Done 2026-12-04:** C and C++ exports take `extern`'s types (a head 15.3's table can't take is
  read again with the body's types above it; the shim casts each argument to its own type),
  Rust takes `&[T]`, `&mut [T]`, `Vec<T>`, `#[repr(C)]` structs, `&S`, `&mut S` and
  `extern "C" fn`, and `// crate:` lines build a block with cargo (§15.3, §15.4, §15.6, §15.7).
  Blocks with plain types keep their shims and cache keys. The review (two finders, a refuter
  each) confirmed 14 of 16, fixed with tests: a struct typedef'd before its fields crashed by
  value (also in `extern`); a trailing `packed`, a `#pragma pack` below a C++ raw string and
  Rust's `repr(packed/align)` were laid out wrong (now refused); types defined differently under
  `#if`/`#else` or `#[cfg]` took one side (now refused); C++ enums, arrays of arrays, array and
  function typedefs made wrappers that didn't compile; the body's `typedef long LONG` lost to V2's
  own; C++ static members were taken as fields; a list for Rust's `&S` overran memory;
  `&'static [T]` was accepted; a path crate edited with an old file date kept its old build (now
  built from a copy); a symlink loop in a crate hung the key

### 5.7 Narrower closure capture, then compiled closures
- [x] A closure keeps only the variables it uses (§5.1, §5.6); values it doesn't use are released
      when their scope ends
- **Done 2026-12-04:** I chose trimmed frames over cells: the resolver marks each slot a function
  made inside its scope uses (`Names.kept`), and a frame left while a closure holds it drops the
  other slots first, in slot order (`env::trim`), so frames, the VM and the collector stay as
  they were. DOCS 8.2's "small helper function" advice is gone. The release-order test was
  written from the new text; the speed is unchanged (closures 219 → 207 ms). The review (two
  finders, a refuter each) confirmed 4 of 4, fixed with tests: a NameError's did-you-mean inside
  a closure lost the trimmed names (and so disagreed with `v2 check`), a block's "pass it in"
  hint lost them too (a function holding a block or naming something undeclared now keeps every
  name in reach), and dropping the last closure over a frame below a cycle no longer rechecked
  the cycle (it never did for an anonymous one: both do now, as 5.1 says)
- [x] Functions that make closures compile too (§5.12)
- **Done 2026-12-04:** a function that makes closures over its own scope (or binds `...rest` or a
  default making a function) compiles as framed code: the walker makes, binds and leaves its frame,
  and the body runs as register code, its own names in that frame and its nested scopes and
  temporaries in registers. A closure made in a nested scope with a frame keeps its function on the
  walker (its loops still compile as regions). Closure makers run faster, in cycles: a straight-line
  one -11%, a tiny one -5%, one with a loop -2% (the walker already compiled its loop as a region);
  the benchmarks move a few percent each way (`while` +3-6%, `errors` -4 to -11%), as they do when
  the committed code just gets one unused op: the dispatch loop's code placement, not framed code's
  work. The new op runs out of line. Two faster designs lost: the function's values in registers hid
  them from 5.1's collector (the review caught its pacing changing), and framed calls in the
  dispatch loop gained nothing and slowed `fib`. Found on the way, fixed with a test: an `op=` by
  name that compiled code hands to the walker made its closure over a borrowed frame, emptied right
  after (an internal error when the closure ran; Phase 4's). `bench/gen.py` makes more closure
  shapes; `diff.py`: no difference on every test and 5,000 generated programs (2,000 logging
  releases). The review (two finders, a refuter each) confirmed 3 of 5, fixed with tests: that
  pacing, `gen.py --py` writing `kept.clear()` (lists have none, so most programs stopped there),
  and an engine block in a walker-run `op=` compiling framed against 5.12's rule

### 5.8 Lua's adapter built in
- [x] `lua` becomes a bridged engine with V2's own adapter (`@export`/`@import`, handles,
      callbacks); Ruby, Go, Java, Zig and C# later, once their toolchains are here
- **Done 2026-12-04:** on Linux `@lua` runs the adapter Phase 3 wrote from the spec, now built in
  like py.py and js.js (`src/adapters/lua.lua`, §14.6): a block's value is its Lua value, args are
  Lua variables, `lua.mod` is `require`, and functions, coroutines, userdata and objects come back
  as handles (Lua's indexing, `#`, `tostring`, iteration of lists, mappings, iterator functions
  and coroutines, `to_v2`; `h.m()` passes `h` as `self` to a method written with `:`). Lua 5.4+,
  found as `lua5.5`, `lua5.4`, `lua`. The protocol runs on two pipes of its own, so `LUA_INIT` and
  C modules writing fd 1 can't break it, and a Lua scanning profile reads Lua's strings, long
  brackets and comments. Windows and macOS keep the run engine (V2 is Linux only since 2026-12-07). The
  review (two finders, a refuter each) confirmed 11 of 12 (9 distinct), all fixed with tests
  that fail without the fix: a runaway recursion took 2.5 minutes to report (the trace walk was
  quadratic; now the innermost 200 levels) and an error over 64 MiB broke the protocol; a
  coroutine yielding inside a V2 call answered requests out of order (now an error); `os.execute`
  children held the protocol pipes, and past fd 9 dash couldn't close them (V2 now puts them at 3
  and 4, for js too); a metatable hidden by `__metatable` gave an internal error or an empty dict;
  a finalizer's last partial line at exit was lost; `to_v2` named a nil key for a list with holes;
  a table with `__pairs` and keys 1..n went through `__pairs`, against the spec (the spec now
  says so); a constant imported in a block got JavaScript's hint. Also: exporting a `local`
  says to drop `local`

**Phase 5 complete when:** every box above passes on Linux (V2 is Linux only since 2026-12-07).
**Passed 2026-12-04** on Linux: every box's tests pass (`cargo test`, clippy clean; the one known
failure is this machine's Node 24 `packages.v2`); every DOCS, README and `llms.txt` example runs
as a test but those `tests/docs/skip.txt` lists, and of those Phase 5's ran by hand where this
machine can (SQLite's two) and were read through where it can't (Ruby's, Windows' message box and
`printf`, the crates.io download; 5.6 built a path crate); compiled code and the walker agree on
all 577 test files and 4,500 generated programs (1,500 logging Python objects' release). CI
hasn't run Phase 5 yet: it runs at my next push, with Lua 5.4.

---

## Phase 6: Finishing and optimizing V2 on Linux

Planned 2026-12-07 (my answers that day): V2 is Linux only from now on. Only Zig and Go get full
engines (Ruby, Java and C# stay run engines). Each milestone starts with its DOCS and INTERNALS
text and ends with a push, so CI checks the oldest versions V2 supports. After this phase:
self-hosting, and an idea of mine.

### 6.1 Linux only
- [x] CI on Linux only, the current tools and the minimum versions (§22.5), the minimum-versions
      job compiling `@rust` blocks with Rust 1.56; Phase 5 pushed, and CI green
- **Done 2026-12-07:** Phases 5's and 6.1's commits pushed; CI green on both jobs. Its first run
  found two real problems, fixed with tests that fail without them: cargo's `error:` lines came
  in color (CI sets `CARGO_TERM_COLOR=always`), so a missing crate's message was "No such file or
  directory"; and a rustc before 1.70 gives no `$message_type`, so with Rust 1.56 a build error
  had no diagnostics. Also: a cargo build's cache entry kept its copies of path crates

### 6.2 Zig blocks
- [x] `@zig` is a compiled block like `@rust` (DOCS 11, §15): library mode with numbers, text,
      lists, `extern struct`s, callbacks and error unions; program mode; calls back into V2; a
      panic stops the run cleanly; tested on the newest Zig and the oldest V2 supports
- **Built 2026-12-07:** DOCS 11 and §15 for Zig (§3.8's scan profile, §7's engine row with Zig
  0.14 as the minimum, the host API's `fatal`); `build/zig.rs`: a tokenizer, the depth-0 walk,
  `extern struct` layouts, the shims and the program wrapper; tests/compiled/zig. A panic prints
  its message at the function's line, then V2 exits as it always does (workers shut down,
  children killed, the run dir removed). Program builds take 0.2 s instead of 7.6 s: V2's light
  panic handler and no segfault handler keep Zig's stack-trace printer out of them.
- **Review:** two finders, a refuter each: 7 distinct findings, all real, each fixed with a test
  that fails without its fix (tests/compiled/zig/review.v2, unit tests, a CLI test):
  - a field named `@"error"` cut the struct's layout short: wrong dicts, and Zig writing past
    V2's copy, which crashed V2;
  - an empty `extern struct` in a callback crashed V2 inside libffi (exit 101); empty structs are
    now refused as Rust's are;
  - shims copied types as source text, so `[] const i64`, or a comment inside a callback's type,
    failed to build; they are written from the tokens now;
  - `@export { * }` exported an `inline fn`, which DOCS 6.1 leaves out;
  - under `CLICOLOR_FORCE` zig colored its errors and V2 lost them (zig gets `NO_COLOR` now);
  - an array field past `isize::MAX` bytes overflowed V2's size arithmetic (exit 101), in Rust's
    and C's struct paths too;
  - the per-import function's `args_json` parameter clashed with a body's own `args_json`.
- **Done 2026-12-07:** CI green with Zig 0.14.1 (the minimum-versions job) and the latest Zig:
  586 `.v2` tests pass in each job, the Zig ones required.

### 6.3 Go blocks
- [x] `@go` is a compiled block (DOCS 11, §15): one library per run for every Go block with
      `@export` (Go's runtime loads once per process); errors and panics as `ForeignError`;
      `// require:` lines for Go modules; program mode; calls back into V2
- **Built 2026-12-07:** DOCS 11 and §15 for Go (§3.8's scan profile, §7's engine row with Go
  1.21 as the minimum); `build/go.rs`: a tokenizer, the statement-start walk for `func`s and
  `type … struct`s, the shims (a deferred `recover()` per export), the run's library (a package
  per block, `main.go` with the C-ABI wrappers) and the program wrapper; `build/mod.rs` builds the
  library once per run from every Go block with `@export` of the files read by then (a block that
  doesn't compile fails alone; one read later says why) and binds each block by its index. Found
  while building it, each with a test: a Go write to a closed stdout made Go's runtime end the
  process with SIGPIPE, past V2's exit steps (the run dir stayed), so the library takes SIGPIPE
  itself; and an error type of the block's own named V2's package (`*u0.Odd`). Go's threads
  never take V2's interrupts: the library loads with them blocked.
- **Review:** two finders, a refuter each: 10 findings confirmed (2 rejected: a package init's
  panic ends the run, which DOCS 11.7 now says; a `go.work` above the cache, now `GOWORK=off`),
  each fixed with a test that fails without its fix (tests/compiled/go/review.v2, cgo.v2,
  failing.v2, unit tests, a CLI test):
  - a struct-looking field inside another spec of a `type ( … )` group replaced the block's real
    struct: wrong values, and Go writing past V2's buffer (a crash with a big struct); `[010]T`
    was read as 10 items (Go: octal 8);
  - a block starting with its cgo preamble didn't build (V2's `//line` comment joined the
    preamble), and a C error in one block's preamble failed every Go block, naming V2's files;
  - a block's own `copy`, `any` or `min` (legal Go) broke V2's generated code: V2's side moved
    to a package of its own (`v2go/rt`), and the block's package names no builtin, imports no
    `"C"`;
  - Go's builtin function names (`delete`, `max`) couldn't be exported or imported;
  - V2's package name showed in Go error types and panic messages (`*Err[v2go/u0.Pt]`);
  - with one block failing to load and another to compile, a good block was told it was "read
    after" the library: the library is built until no block is left to blame;
  - a loop printing only from Go never stopped when stdout's reader went away (`__v2_flush`
    reports it now);
  - type spellings in messages and a callback result written `(int64)`.
- **CI's findings:** Go 1.21 prints a body's `//line` name without its package folder and groups
  comments by the directive's lines, which failed 4 tests there; the body now starts at line 5
  (`go::LINE_BASE`) and both names are read.
- **Done 2026-12-07:** CI green with Go 1.21.13 (the minimum-versions job) and the latest Go.

### 6.4 Interpreter speed
- [x] fib, calls, closures, lists and dicts at or under Python 3.14 on my machine (or, where that
      needs a redesign, the gap and what closing it takes, reported), no other benchmark slower;
      `bench/diff.py` finds no difference
- **Built 2026-12-07** (one change at a time, judged by instruction counts and many-run medians:
  cycles on this machine swing ±10% between identical runs):
  - a builtin called from compiled code whose positional arguments fill its parameters goes
    straight to its function (`len(xs)`: −36% cycles), and a method call's object that isn't a
    function stays in its register;
  - `xs.push(a, b)` appends straight onto the list (it made four allocations: 86 → 48 ns a push);
  - `call_value`'s compiled callbacks (`map`, `filter`, a `sort` key, a function a dict holds)
    and named calls whose left-out parameters default to literals run in a window, as compiled
    calls do, with no argument list made;
  - a returned int goes straight to the caller's register, and call records are written and
    dropped in place (both were store-forwarding stalls);
  - `sort()` without a key sorts a list of only ints or only strings in place;
  - leaving a frame whose last closure the trim let go of, with only plain values left in it,
    needs no walk, and frames a closure was made over go back to the frame pool.
- **Review:** two finders, a refuter each. Confirmed: on the new compiled paths a call refused at
  the depth limit still counted a frame for 5.1's collector, so collections came earlier than on
  the walker (tests/engines/py/collector_refused_calls.v2). Rejected as not 6.4's, but fixed: the
  old walk path broke 5.1 twice, skipping a due collection after a frame it found garbage and
  marking a garbage frame's strings as counted, so the new path and the old one paced
  collections differently (collector_due_after_garbage.v2, collector_counted_once.v2). Before the
  review I found my first no-walk rule changed the release order when a kept closure leads to
  another frame (frame_release_trim.v2). Each test fails without its fix; tests/host/functions/
  speed_paths.v2 pins the new paths, with the same output from the build before 6.4.
- **Checks:** `bench/diff.py`, VM against walker: 922 programs (tests, benchmarks, 300 generated)
  and 200 generated ones logging Python objects' release, no difference; the build before 6.4
  against this one on the same set: only the two tests of the fixed pacing differ.
- **Numbers** (medians: before and after of 9 runs alternating the two builds, V2 / Python of 11
  runs alternating with Python 3.14; instructions from `perf stat`):

  | Benchmark | Before | After | Python | V2 / Python | Instructions |
  | --- | --- | --- | --- | --- | --- |
  | fib | 260 ms | 251 ms | 175 ms | 1.45 | −3.1% |
  | calls | 192 ms | 159 ms | 155 ms | 1.03 | −4.9% |
  | closures | 206 ms | 161 ms | 114 ms | 1.42 | −20.4% |
  | lists | 133 ms | 88 ms | 97 ms | 0.89 | −40.9% |
  | dicts | 148 ms | 125 ms | 87 ms | 1.41 | −7.8% |

  The others: loop −6%, while −3%, strings −14%, errors −1%, primes −6% in time; the engine
  benchmarks (first_py/js/ts, both, py_calls, c_calls, extern_calls) unchanged (±0.6%
  instructions, their time is the other languages').
- **The gap, and what closing it takes** (the plan's stop rule):
  - fib (1.45): a compiled call costs about 640 instructions: a call record (its name an `Rc`
    clone), an activation, the callee's `Rc` clone and drop, 24-byte `Option<Value>` registers,
    and the collector's per-exit bookkeeping. Python 3.14 pushes a frame on a contiguous stack,
    with immortal small ints. Closing it: traces read from the activations instead of a record
    per call, callees borrowed, 16-byte values: a redesign of 5.12's calls and of `Value`.
  - closures (1.42): a closure holds its whole frame, so one kept in its own frame is a cycle
    the collector must look at, and such frames live on the heap. Python's closures capture
    cells, never frames. Closing it: closures that capture cells (5.6, 5.7 and 5.1 redone).
  - dicts (1.41): builtins and methods take a `Vec<Value>` (an allocation and the binder's layers
    per call), and a string carries no hash, so a dict past 8 keys hashes the key (SipHash) at
    every lookup, where Python reuses the hash stored in the string. Closing it: builtins over
    borrowed argument slices (every builtin and method changes) and strings that keep their hash.
  - calls (1.03) is within this machine's noise of Python; its remaining cost is the same
    argument lists.
- **Done 2026-12-07:** CI green on both jobs (the latest tools and the minimum versions).

### 6.5 Calls into other languages
- [x] A call into Python, JavaScript or Lua costs half what it did (py_calls: 363 ms → 180 ms or
      less), VEP/1 unchanged
- **Built 2026-12-07** (VEP/1 unchanged; js_calls and lua_calls added to bench/):
  - V2 waits awake for a worker's reply for up to 50 µs before it sleeps in `poll`: a sleep and a
    wake-up per call cost more than that wait (this machine's pipe round trip: 4.8 µs asleep,
    2.6 µs awake);
  - the watchdog is woken only by a deadline sooner than its next tick, not twice a call;
  - py.py and js.js wait awake for the next request the same way (Python with `select.poll`,
    Node through a non-blocking twin of its pipe), each bounded by a count of tries; Lua's
    standard library can't, so lua.lua blocks as before;
  - py.py makes its JSON encoder and decoder once and wakes waiting writer threads only when
    there are some; js.js reads a function's source once to know a class; lua.lua's JSON parser
    makes no closures per frame and searches for whitespace only where some stands (7.1 →
    5.0 µs a call frame); V2 takes a reply's value out of the frame instead of copying it.
- **Review:** two finders, a refuter each; 6 confirmed, each fixed with a test that fails on the
  build before its fix (tests/engines/py/spin_clock.v2, select_shadow/, js/spin_clock.v2,
  js/frozen_error.v2, lua/cstack_reply.v2): the waits read clocks a block can mock or freeze
  (a crashed worker, or one spinning at 100% CPU while idle), py.py's new `import select` hid a
  project's select.py, a frozen `Error` crashed js.js, and lua.lua's parse took a C level more.
  Rejected: a pre-existing failure for objects whose class can't be hashed, unchanged.
- **Numbers** (medians of 15 runs alternating the build before 6.5 and this one, on a busy
  machine, so the times run high; a call is the benchmark's time less its engine's start):

  | Benchmark | Before | After | A call, before → after |
  | --- | --- | --- | --- |
  | py_calls | 422 ms | 252 ms | 18.8 → 10.3 µs (−45%) |
  | js_calls | 316 ms | 199 ms | 14.2 → 8.4 µs (−41%) |
  | lua_calls | 439 ms | 305 ms | 21.6 → 14.9 µs (−31%) |

  first_py, first_js and both unchanged.
- **The gap, and what closing it takes:** a Python or JavaScript call is now the pipe's round
  trip awake (~2.6 µs), JSON both ways (~2 µs in Python) and each side's own work (~5 µs); half
  would need a cheaper encoding or transport, which VEP/1 fixes (frames of JSON over pipes): a
  VEP/2 with a binary codec or shared memory. Lua's worker can't wait awake without a C module
  (its standard library has no `poll`), and its pure-Lua JSON parse is a third of its call.
- **Accepted 2026-12-07** as it is: −45%, −41% and −31% a call is 6.5's result; the rest needs a
  VEP/2, which isn't planned.

### 6.6 Startup
- [x] V2's and the adapters' own share of a first block's time cut, until what's left is the
      interpreter's own start
- **Where a first block's time went** (this machine, warm caches, before 6.6):
  - first_py, 42 ms: Python's own start 7 ms, py.py's standard-library imports about 17 ms,
    compiling py.py's 2,000 lines 11 ms, the rest (V2, the handshake, the block, the exits) 7 ms;
  - first_js, 25 ms: Node's own start 14 ms, js.js's top level about 6 ms (3 of it `require`s),
    Node's exit about 5 ms;
  - first_ts, 52 ms: first_js and about 25 ms of Node's type stripper, a WebAssembly module it
    loads at the first `.ts`;
  - Lua starts in 0.5 ms. Compiling js.js or lua.lua takes about 1 ms, so Node's compile cache
    changed nothing.
- **Built 2026-12-07:** Python starts `boot.py`, which runs py.py's code from
  `~/.v2/cache/adapters/`, compiled at the first start: a file per py.py, Python version,
  optimization level and column setting, owner-only, filled by a rename (INTERNALS 14.1). Later
  starts skip the 11 ms compile.
- **Review:** two finders, a refuter each; 8 confirmed (6 different bugs), each fixed with a test
  that fails without its fix: one run's `-OO` or `-X no_debug_ranges` decided what later runs got
  (now a file each); the cache's name went in an environment variable that sitecustomize and
  `/proc` saw and that a variable of the user's could redirect (now written into boot.py); a
  TMPDIR through a symlink and `..` stopped Python starting (boot.py normalized the path; now only
  the file name changes); a failed write of boot.py said "cannot start Node.js"; a start killed
  between its write and its rename left a `.tmp` file for good (a miss now removes those more
  than a day old). Rejected: the names boot.py leaves in `__main__`; a file that loads but isn't
  py.py's code (only tampering makes one, as with 15.6's libraries).
- **Numbers** (medians of 21 runs, twice, alternating the build before 6.6 and this one):

  | Benchmark | Before | After |
  | --- | --- | --- |
  | first_py | 42.4 ms | 31.4 ms (−26%) |
  | both | 65.8 ms | 55.5 ms (−16%) |
  | first_js | 25.4 ms | 25.6 ms |
  | first_ts | 51.9 ms | 52.0 ms |

- **What's left, and why the box waits for my call:** past Python's own start, a first block
  still pays py.py's standard-library imports (about 17 ms; `re` alone is 3 ms, through json,
  inspect and traceback). They are early on purpose: imported before a project's folders join
  `sys.path`, so a project's `json.py` or `inspect.py` can't replace them (13.5, 14.3). Making
  them lazy needs an import that reads only the standard library. JavaScript's adapter top level
  (6 ms), Node's exit and TypeScript's stripper are Node's own or need a smaller js.js.
- **Accepted 2026-12-07** as it is: py.py's early imports stay, as the protection they give is
  worth their 17 ms.

### 6.7 v0.1.0 for Linux
- [x] DOCS, README and `llms.txt` describe Linux only; the release checklist below; a draft
      release with the Linux binary, which I publish
- **Done 2026-12-07:** DOCS, README, `llms.txt` and CONTRIBUTING describe Linux only (the
  "partly built" notes, the per-OS notes, PowerShell and the other downloads gone; one line says
  v0.1.0-alpha.2 was the last build for Windows and macOS); INTERNALS keeps its Windows and macOS
  parts, marked unmaintained; `release.yml` builds and checks the Linux binary only, no longer
  checks `install.ps1` (which keeps installing alpha.2), and marks a release a pre-release only
  when its tag has a suffix. Claims I rewrote were run against the binary (UTF-16 output of
  `exec`, the read-only hint, an unreadable module, the versioned library search).
- **Release 2026-12-07:** I OK'd it. The version bump (0.1.0 in Cargo.toml and `install.sh`, whose
  Mac branch points to alpha.2's own installer) was pushed right before the release run, so the
  one-line install on `main` names an unpublished release only until I publish the draft
  `release.yml` made. Published 2026-12-08: the tag `v0.1.0` is a56b0fa, and its two downloads
  answer.

**Phase 6 complete when:** every box above passes on Linux, and CI is green. **Done 2026-12-08.**

## Phase 7: Machine code and cheaper calls

Planned 2026-12-08 from two throwaway prototypes of my idea (in `proto/`, not in git; ROADMAP
log). V2's compiled functions and loops get machine code, made by copy-and-patch (INTERNALS
5.13), and compiled calls get cheaper. Linux on 64-bit Intel/AMD; elsewhere the VM runs as now.
The prototype ran int loops 5x faster than a lean interpreter but fib only 2.4x faster, and V2's
calls cost about 640 instructions each (fib), mostly bookkeeping: so the calls come first.
Every milestone keeps 5.12's rule (output, errors, traces, the order of releases and the
collector's counting stay the walker's), starts with its DOCS and INTERNALS text, and ends with
a review, its fixes and a push. A goal that needs a redesign is reported with its gap, as 6.4's.

### 7.1 Cheaper compiled calls
- [x] A call from compiled code to a compiled function costs at most 450 instructions in fib
      (from about 640), no benchmark slower, `bench/diff.py` finds no difference (532: the gap
      is below)
- **Built 2026-12-08:**
  - no call record for a compiled call made from compiled code: its activation is the record
    (the callee in its register names it, its call op's site is where it was called, `calls_at`
    places it among the records), so traces, the depth limit, the `ulimit -v` message and a
    worker's frames spliced into a V2 error read both stacks (5.8, 5.9);
  - a declaration remembers whether it runs in a window (`FuncDecl.window`: its code's address,
    or none) and `Code.nparams` its parameter count, so a call no longer walks from the callee to
    its code twice;
  - a return takes the callee out of its register by its pointer alone (`take_callee`) and puts
    the result into the emptied register: a whole register copied out and read back in parts
    stalled;
  - the call's span is read only for an error, and the callee's register unchecked, as `reg` is;
  - debug builds take `V2_TEST_VM_DUMP`, which prints each compiled code's ops.
- **Numbers** (instructions, `perf stat`): fib −16.5%, errors −8.9%, calls −6.0%, loop −4.6%,
  primes −4.1%, while −3.8%, closures −1.7%, lists −1.5%, dicts −1.3%, strings −0.5%. fib's time
  233 → 190 ms (−19%). `calls` ran 8% slower in time with 6% fewer instructions: code placement,
  as both builds with every block aligned (`-C llvm-args=-align-all-nofallthru-blocks=6`) gave
  764M and 760M cycles.
- **The gap:** a fib call costs 532 instructions, not 450. What's left is mostly the VM's cost
  per op, about 36 instructions (an empty `while` pass is 109 for its 3 ops), and a fib call
  runs 9 ops: what 7.2 and 7.3's machine code replaces.
- **Review:** two finders (traces and the depth count; the window cache and the order of
  releases), no bugs. 929 programs (tests, benchmarks, 300 generated) give the same output,
  errors and exit codes as v0.1.0, as did the finders' (random mixed call chains compared down to
  10,001-frame traces, V2 errors crossing Python, JavaScript and Lua, the release order of Python
  objects, 1,300 generated programs). Under `ulimit -v`, recursion through the walker stops a few
  calls earlier (`run_code`'s frame grew 16 bytes), as 5.9 and 5.12 allow.

### 7.2 Machine code for ints and loops
- [x] Function bodies and loop regions whose ops all have stencils run as machine code (ints,
      bools, moves, compares and jumps, `for` over a range, `while`, `return`): primes at least 3x
      faster than v0.1.0, loop and while at least 2x, no benchmark slower; `bench/diff.py` finds
      no difference between machine code and the VM, nor the VM and the walker (while and the
      VM's own path: the gaps below)
- **Built 2026-12-08** (INTERNALS 5.13): `src/runtime/jit/` (`stencils.c`: 128 stencils in C,
  compiled by clang into the checked-in `stencils.rs` by `gen.py`, a unit test failing when it's
  stale; `mod.rs`: the value layout read at start, assembling, memory never writable and
  executable at once) and `interp/machine.rs` (each op's stencil, the state shared with C, the
  Rust helpers). A code gets machine code when every op in its loops has a fast path; an op it
  doesn't do hands the rest of the run to the VM's loop, which is unchanged (in a function this
  big, one more value held through the loop moved its registers and cost every op 4 to 13
  instructions a pass, measured; a second copy of the loop un-inlined its helpers). Machine code
  that keeps falling back before its last loop's end gives up. Outer names go through helpers
  (frames are Rust's layout); `Enter` and `Leave` are done in place. Debug builds take
  `V2_TEST_NO_JIT`, and `V2_TEST_VM_DUMP` says which codes got machine code.
- **Review:** two finders (an oracle fuzzer from DOCS run five ways, and a reading of each stencil
  against the VM's op), the same two of their findings confirmed by both, each fixed with a test
  that fails without it: the layout check made a list and a dict that counted toward the next
  collection, so it came two values early (tests/engines/py/collector_machine_code.v2); a panic in
  a helper aborted instead of exiting 101 (`a_panic_under_machine_code_exits_101`, with the debug
  trigger `V2_TEST_PANIC_STEP`); and every run of a function that does anything after its loop
  counted as falling back, so machine code gave up after 64 calls (a unit test). Also fixed: a
  negative immediate would have left a code without machine code, and a mapping that can't be
  made executable leaked. The fuzzer's 5,900 programs (3,000 run again on the final build), and 931
  tests, benchmarks and generated programs with Python objects logging their release, give the
  same output with and without machine code.
- **Numbers** (wall-time medians of 11 runs against v0.1.0): primes 48.6 → 12.9 ms (3.8x), loop
  185 → 89 ms (2.1x), while 143 → 132 ms (1.09x), fib −20% (7.1's), errors −7%, calls −3%;
  closures +6.6%, strings +5.3% (neither gets machine code; their instructions are +0.0% and
  +0.6%, and with every block aligned the VM's path is within 2% of 7.1's: placement).
- **The gaps:** while (1.09x): its loop is four outer-name ops, each a call into Rust (the frame's
  slots are a `RefCell` whose borrow flag Rust doesn't let machine code see), and each call also
  guards against a panic. Closing it takes machine code reading frame slots in place (their
  layout read at start, as values' is) or keeping a loop's outer ints in registers while nothing
  in the loop can see the frame. The VM's own path moves ±3% in instructions with any change to
  the crate (how it splits into codegen units), which no change to the loop can hold still.

### 7.3 Calls in machine code
- [x] Compiled calls and returns, names read from outer scopes, and builtins given positional
      arguments run from machine code: fib at least 2x faster than v0.1.0 (under Python 3.14's
      time on my machine), no benchmark slower
- **Built 2026-12-08** (INTERNALS 5.13): a first version did each call through Rust helpers
  doing what the VM's `Call` and `Ret` do, and fib got 18% *more* instructions than on the VM:
  a helper call per op costs what the VM's dispatch saves. So the common case is done in
  machine code itself. Each `Prep`, `PrepEnv` and `Call` has a cache: the compiled closure it
  last saw (by its `Rc`'s address) and what a call of it needs. For that callee, `PrepEnv` reads
  the outer name through the frame's slots in place (their layout, a `RefCell`'s borrow flag and
  a `Vec`'s words, read at start as values' is) and counts the window; `Call` checks the depth
  against 5.9's limits, moves the arguments, pushes the VM's activation and jumps to the callee's
  machine code; `Ret` ends the activation and jumps back (return addresses kept by activation
  index). A cache stands while an epoch counter does: freeing a closure (another function's can
  be made at its address: a test shows the wrong code ran without it) and giving up move it.
  Everything else is a helper: a callee without machine code runs on the VM and returns to
  machine code; builtins, workers' functions and `extern` are called from machine code, which
  goes on (7.2 handed the rest of the run to the VM there), their errors going to the `try` that
  takes them. `Get` of a function, `EnvSet` of any value and `StopIfInterrupted` (every `try` has
  one) got fast paths. Code without loops gets machine code when it makes calls or every op has a
  fast path; Rust enters only code that loops or makes calls (entering costs more than short code
  saves: `calls` and `closures` were 4% slower before that). The VM's loop is unchanged.
- **Review:** two finders (an oracle fuzzer from DOCS and INTERNALS run four ways: 2,920 programs
  and probes for `finally`, Python and JavaScript calling back into recursion, `exit`, Ctrl+C,
  `extern` and C callbacks, release order and the collector; and a reading of each stencil and
  helper against the VM's op, with 300 programs of its own). Both found one thing: under a memory
  limit (`ulimit -v`), where the stack and not the 10,000 calls stops a recursion, machine code
  goes a few calls further or less far than the VM (1 in a release build, up to 28 in a debug
  one): it measures the stack where its run starts, the VM inside its own bigger frame. Kept, as
  5.9 and 5.12 already allow it of the VM against the walker; 5.13 now says so. Also from the
  review: the state block's and the caches' offsets are checked by both C and Rust when built.
  My tests (tests/host/functions/machine_calls.v2, machine_trace.v2,
  tests/engines/py/collector_machine_calls.v2) each fail without the fix they cover: with the
  epoch not moved, closures of one function ran another's code at the same address; with a
  call's window not counted, the collector freed a cycle at iteration 49,969, not 8,328. 1,500
  random call-heavy programs, every test, 800 generated programs, 300 logging Python objects'
  release and 7.2's 3,000 give the same output with and without machine code (the 1,500 also
  against the walker).
- **Numbers** (wall-time medians of 11 runs, v0.1.0 → 7.3): fib 234 → 96 ms (2.4x; Python 3.14:
  163 ms), loop 185 → 94 ms, primes 48.7 → 12.8 ms, errors −8%, while −4%. In instructions every
  other benchmark is within +0.7% of 7.2 (none of them runs machine code: their loops have named
  arguments, methods or strings, 7.4's), lists +1.8% and dicts +1.3% against v0.1.0 as in 7.2;
  in time they move ±2-10% from run to run on this machine, both ways, even with every block
  aligned.
- **The gaps:** the depth a memory limit allows (above). The epoch is one number: a loop that
  makes and frees a closure on each pass misses every call cache and takes the helpers' way
  (correct, slower).

### 7.4 The common ops
- [x] Floats, lists, dicts, strings, members, methods and f-strings run from machine code (the
      VM's own code for each op, called from it), so most compiled functions in tests/ and bench/
      get machine code; calls, closures, lists, dicts and strings at least 1.3x faster than
      v0.1.0, none slower (1.3x: the gap below)
- **Built 2026-12-08** (INTERNALS 5.13): every op has machine code. The VM's ops (all but the
  jump, the calls and the returns) are one text, `op_arms!`, expanded in the VM's loop and in
  `machine_op`, which machine code calls for an op without a stencil and for a stencil's slow
  path: an op no longer hands the rest of the run to the VM. Moving the arms into a function the
  loop calls made the VM up to 30% slower (an op returning what it came to cost every op 14
  instructions, a second `match` 2 to 6); the macro keeps the loop as it was compiled (within
  ±3%). Copies of strings, bytes, lists, dicts and functions (`Get`, `Dup`, constants) are done
  in machine code, their layout checked at start (a string that grew keeps its pointer 8 bytes
  further: both kinds of string share a tag); floats, and `/` of ints, go to a small helper
  (where `ops::binop` can't fail; errors stay the VM's). A call to the VM's code costs about 60
  instructions against the VM's 8 for dispatch, so a loop whose ops are mostly such calls stays
  on the VM: each code's loops are weighed (`make_on`); code without loops always gets machine
  code, for machine code's calls. A call that reaches no machine code counts as handing an op to
  the VM, so a loop whose calls all go to builtins or the walker ends up on the VM (closures was
  10% slower before that). Debug `V2_TEST_JIT_ALL` makes machine code for every code, so tests
  and `bench/diff.py` run every op through it.
- **Review:** two finders (an oracle fuzzer from DOCS run three ways, 1,750 programs and probes
  with handles, aliasing, failing dict literals and f-strings, regions that return; and a reading
  of each moved arm, diffed mechanically against the old loop, and of each new path). No
  difference in output. Fixed: after a helper's panic, its slow path (now the VM's code for the
  op) ran the op again and machine code went on before exiting 101 (the test fails without the
  fix, with `V2_TEST_PANIC_STEP=env`); a failed member lookup of an imported class dropped the
  object after the error's unwinding on the VM, before it in machine code and the walker (the VM
  now drops it first, as its other arms do). Found, older than Phase 7: when the collector runs
  changes from run to run on the walker too (5.1 counts values by address, and malloc's reuse of
  addresses varies with other threads): left for its own change. 1,600 programs mixing ints and
  floats, every test, 1,600 generated, 300 logging Python objects' release, 4,500 from the
  earlier fuzzers give the same output on machine code (every code as machine code too), the VM
  and the walker.
- **Numbers** (v0.1.0 → 7.4, instructions; wall-time medians of 11): errors −27% (194 → 141 ms),
  calls −15% (152 → 135 ms), lists −1%, dicts −0.4%, closures −0.8%, strings ±0; fib, loop and
  primes as in 7.3. A float loop (`s = s * 1.5 + i`) runs in 2.6x fewer instructions than on the
  VM. In time closures is +5% and strings +2.5% (7.2: +6.6% and +5.3%): with every block aligned
  closures is 1.5% faster than 7.3, strings 3.5% slower, as the crate's inlining moved.
- **The gaps:** 1.3x for calls, closures, lists, dicts and strings is out of machine code's
  reach: in those benchmarks the VM's dispatch is under 10% of the time; the rest is the
  runtime's own work (a method found by name at each call, an argument vector per call, values
  copied and dropped through Rust's generic code, allocation), the same with or without machine
  code. Closing it means speeding those paths up, which helps the VM as much. Each function's
  machine code takes at least a page (20,000 small functions: 211 MB against 150 without); in
  debug builds the stack the native call paths take differs more (recursion through a named call
  stops about 500 calls apart, 5.13).

### 7.5 Phase close
- [x] DOCS' "Is it fast?" and `llms.txt` say what runs as machine code; numbers against v0.1.0
      and Python 3.14; every DOCS example and test passes with machine code on and off; CI green
- **Done 2026-12-08:** DOCS' answer to "Is it fast?" no longer calls V2's code an interpreter:
  functions and loops are compiled to machine code, with the numbers below, and `llms.txt` says
  so in a line (keep loops in V2; number crunching in a compiled block). The `.v2` tests, DOCS'
  examples among them, pass with machine code off (`V2_TEST_NO_JIT`), as it chooses, and on for
  every code (`V2_TEST_JIT_ALL`), the one failure each way being Node 24's `packages.v2`.
- **Numbers** (wall-time medians on my machine; Python 3.14.10 running the same programs, ported
  in my scratchpad, each printing the same):

  | benchmark | v0.1.0 | Phase 7 | Python 3.14 |
  | --- | --- | --- | --- |
  | fib(32) | 236 ms | 97 ms | 172 ms |
  | loop (10M) | 184 ms | 87 ms | 511 ms |
  | while (10M) | 142 ms | 134 ms | 767 ms |
  | primes (100k) | 49 ms | 13 ms | 99 ms |
  | calls | 151 ms | 136 ms | 146 ms |
  | closures | 157 ms | 164-171 ms | 113 ms |
  | lists | 80 ms | 80 ms | 87 ms |
  | dicts | 121 ms | 121 ms | 82 ms |
  | strings | 115 ms | 118 ms | 293 ms |
  | errors (try/catch) | 194 ms | 141 ms | 250 ms |

  In instructions no benchmark is above v0.1.0 (closures −0.8%, strings ±0); in time closures and
  strings sit 2-5% above it, as they did before Phase 7 (placement, 7.2).

**Phase 7 complete when:** every box above passes on Linux, and CI is green. **Done 2026-12-08.**
Release 2026-12-08: I OK'd v0.2.0. The version bump (Cargo.toml, `install.sh`, DOCS' doctor
output) went out in a `[release]` commit, so `release.yml` made the draft I publish; the installer
checks (`tests/install/smoke.sh`, `paths.sh`) passed on my machine first.

---

## Phase 8: `v2 build`, a V2 program as one file

Planned 2026-12-08 with my OK (the first step of self-hosting and the APE, Later). `v2 build
app.v2` compiles a script and the V2 files it imports into one executable; `--ape` makes it an
Actually Portable Executable with Cosmopolitan's `cosmocc`. A built program does what `v2 app.v2`
does: the same output, errors, traces and exit codes (DOCS 15.1). Plain V2 only at first: blocks,
`@import`, `extern` and the engine builtins are refused when building. The compiler is Rust inside
`v2` and follows the walker (5.6-5.8: the bytecode leaves some code to the walker, which a built
program doesn't have); the runtime is new C, `v2rt` (INTERNALS ch. 23), the base for self-hosting.
Every milestone starts with its DOCS and INTERNALS text and ends with a review and a push.

### 8.1 Design
- [x] DOCS 15.1 (the command, what it takes and refuses, what a built program does), INTERNALS
      19.5 (the command) and ch. 23 (the compiler, the C runtime, conformance)

### 8.2 The core
- [x] `v2 build` makes a native executable with the C compiler `@c` uses: values, frames,
      functions, closures, control flow, errors and traces, exit codes and `print`; a harness mode
      builds every test without blocks and compares it with its `.out`; fib, loop, primes and
      errors build and print the same as `v2`

### 8.3 Builtins, methods and modules
- [x] Every builtin but the engine ones, every method, `import "x.v2"`, f-strings, JSON, files,
      `input` and `exec`: every test without blocks gives the same output, errors and exit code
      built as run

### 8.4 `--ape`
- [x] `v2 build --ape` makes an APE with `cosmocc`: the built tests pass as one on Linux (macOS,
      Windows and the BSDs are untested here, and DOCS says so)

### 8.5 Phase close
- [x] Speed: the generated code reads ints in place (floats on an inline path) and keeps frames
      in C variables, so a built program runs the benchmarks at least as fast as `v2 app.v2` with
      its machine code (8.2's first version is 1-16x slower on arithmetic loops, faster on
      closures and dicts); and smaller: 8.3's C is about 44 times the script's size, and gcc needs
      about 2 GB for an 8,000-line script (its common paths as runtime calls instead)
- [x] DOCS' example and `llms.txt`; numbers (build time, size, speed against `v2 app.v2`); every
      test without blocks passes built in CI; CI green

**Phase 8 complete when:** every box above passes on Linux, and CI is green.

---

## Phase 9: make V2 fast

Planned 2026-12-09 with my OK (plan ~/.claude/plans/cheerful-dreaming-platypus-of-9eaf89b7-3c83-49e9-84f6-7796b940e7e7.md):
no release and no self-hosting until V2 is clearly fast. Measured that day: dicts 1.6x slower
than Python 3.14, calls and lists even, floats barely faster, Node 3-10x faster than `v2`
everywhere. Goal: `v2 app.v2` clearly faster than Python everywhere, near Node on most
benchmarks, and number code within about 2x of C. A target missed is reported as a gap with its
numbers, never hidden.

### 9.1 Measure
- [x] Python, Node and C ports of the benchmarks and `bench/compare.py` (one table of medians),
      plus two realistic programs (text processing, JSON in and out)

### 9.2 Dicts, strings, lists and method calls
- [x] JSON straight between values and text; the VM's own paths for `len(x)`, `d.get(k)`,
      `d.get(k, x)`, `xs.push(…)`, `xs[i]`, `d[k]`. Gap: dicts 103 ms (goal 50), lists 76 (45),
      strings 111 (80), text 163 (Python 120), jsonio 77 (Python 63): the cost is each op's own
      work in Rust, and a leaner-values prototype gave 5-14%. My call (2026-12-09): number code
      to native code (9.5), then block-free scripts on the C runtime (9.6), whose built programs
      already beat Python on these

### 9.3 and 9.4 (folded into 9.5 and 9.6, 2026-12-09)
Machine code was measured worth almost nothing over the VM (9.2's log), so stencil work for
top-level loops, floats and calls wouldn't reach their goals (floats ≤ 50 ms, loop ≤ 40, while
≤ 50; fib ≤ 60, calls ≤ 70, closures faster than Python): number loops and calls go to 9.5, the
rest to 9.6.

### 9.5 A native tier for number code
- [x] Functions and loops that only work on numbers, bools and null compiled to typed C by the
      system C compiler in the background, cached, entered at a function's start or a loop's
      head; any surprise (overflow, `% 0`, a type) bails with nothing written back and the VM
      runs on from there; no C compiler: the JIT only. fib ≤ 10 ms; number loops within 2x of C
      plus startup

### 9.6 Block-free scripts on the C runtime
- [x] `v2 app.v2` for a script with no blocks: built in the background with `v2 build`'s
      compiler (9.5's typed code for number functions, the C split into files compiled on all
      cores), cached, and run as that program from the next start; scripts with blocks stay on
      the interpreter. Calls, closures, dicts, lists, strings and text faster than Python
      (gap: jsonio stays 1.4x slower than Python, 86 ms against 63)

### 9.7 Phase close
- [x] Numbers against Python, Node and C in DOCS, llms.txt and here; differential checks over
      the tests and generated programs (bailing ones too); CI green

Phase 9's result (ms, medians of `bench/compare.py` on my machine; `v2` from its second run):

| | `v2` at 9.1 | `v2` now | built | Python 3.14 | Node 24 | C -O2 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| fib | 102 | 9.3 | 8.4 | 155 | 32 | 2.5 |
| loop | 91 | 3.6 | 2.9 | 431 | 23 | 4.8 |
| while | 139 | 3.5 | 3.2 | 664 | 23 | 4.9 |
| primes | 13 | 5.6 | 5.0 | 95 | 19 | 4.7 |
| floats | 223 | 5.6 | 5.1 | 284 | 20 | 4.7 |
| calls | 129 | 68 | 66 | 132 | 18 | |
| closures | 157 | 60 | 59 | 95 | 24 | |
| lists | 83 | 49 | 47 | 76 | 61 | |
| dicts | 121 | 61 | 60 | 72 | 23 | |
| strings | 115 | 94 | 93 | 285 | 52 | |
| errors | 138 | 34 | 33 | 222 | 93 | |
| text | 208 | 101 | 100 | 115 | 66 | |
| jsonio | 121 | 87 | 84 | 65 | 48 | |

Against the goals: number loops at C's time, `fib(32)` 3.7x C's (goal 2x); faster than Python
everywhere but jsonio (1.34x slower), and only 1.1-1.2x on text and dicts; faster than Node on
number code, lists and errors, 1.5-3.7x slower on calls, closures, dicts, strings, text and
jsonio. A first run from an empty cache runs on the interpreter (fib 40 ms, dicts 106, text 167);
a run of 50 ms or more builds its program in about half a second, runtime included.

### 9.8 Parallelism
Chosen 2026-12-09 from three options (a builtin on forked copies of the program; threads with
memory of their own, which would have touched every counter, cache and global of both runtimes;
nothing):
- [x] `parallel(items, f, workers: null)` (DOCS 3.11, INTERNALS 5.15): `f` over a list's items in
      forked copies of the run, one per core, giving what a loop calling `f` on each item would
      (results, output in the items' order, the first failure); results copied back as data; a
      copy reads no stdin and runs no block; built programs the same (`v2rt/parallel.c`)

**Phase 9 complete when:** every box above passes on Linux, and CI is green.

---

## Release checklist (v0.1.0, Linux)

- [x] CI from §22.5 green, with `V2_TEST_REQUIRE` set so missing engines fail
      instead of skipping (all nine engines, both jobs: 6.6's run, 2026-12-07)
- [x] Every runnable DOCS.md example runs as a test, with fixtures (cookbook included);
      fragments, and examples that need software outside the CI matrix or a GUI (MessageBoxA), are
      checked by hand (5.1, and again at Phase 5's close)
- [x] Drop "being built" and the ROADMAP pointer from the status lines of DOCS.md and INTERNALS.md
      (keep DOCS.md's pointer to INTERNALS.md and INTERNALS.md's "DOCS.md wins" sentence) (6.7)
- [x] A short `README.md`: what V2 is, the taste example from DOCS 1, install, links to DOCS and
      this roadmap (5.1: its quickstart instead of the taste example)
- [x] Tag `v0.1.0` (2026-12-08)

---

## Later (not designed yet)

These need a DOCS + INTERNALS design pass **before** any code:

- Phase 8 (`v2 build`) is the first step of what follows: self-hosting on top of its C runtime.
- After Phase 7, the rest of my idea (2026-12-07): self-hosting, and V2 built as an Actually
  Portable Executable (Cosmopolitan: one file that runs on Linux, macOS, Windows and the BSDs).
  V2 is a glue language that is interpreted and compiled. The APE prototype (2026-12-08) ran
  everything V2 needs from the system in one Cosmopolitan file, but Rust can't build a correct
  one (no Rust target for Cosmopolitan: its layouts, thread-locals and raw Linux syscalls
  differ), so the APE comes with self-hosting: V2 compiled by V2 into C built with cosmocc. The
  same compiler would let me compile my own programs into one file.
- Ruby, Java and C# stay run engines (2026-12-07: only Zig and Go get full engines, Phase 6)

---

## Progress log

| Date | What happened |
| --- | --- |
| 2026-09-30 | Old V2 evaluated; decision to reboot around the polyglot system |
| 2026-10-01 | Old project archived in `old/`; DOCS.md, INTERNALS.md and this roadmap written; branch `v2-reboot` |
| 2026-10-01 | 0.1: crate, dependencies, module tree, threads, CLI parser, test harness, CI file |
| 2026-10-01 | 0.2 + 0.3: source map, error rendering, the lexer; `print` end to end |
| 2026-10-01 | 0.4: block scanning, `@export`/`@import` directives, dedent, `UnitLoc`, `extern` bodies |
| 2026-10-01 | 0.5: parser, AST, static checks, `ffi/cdecl` |
| 2026-10-01 | 0.6 + 0.7: the interpreter core (values, operators, methods, closures, control flow, errors, the stack guard) |
| 2026-10-01 | 0.8: V2 modules (`import`, R49) |
| 2026-10-02 | 0.9: the JSON codec (plain mode) and the engine-free builtins |
| 2026-10-02 | 0.10: config, CLI and exit paths; the Phase 0 exit audit. **Phase 0 complete** (Windows; Linux in WSL) |
| 2026-10-02 | 1.0: `engines/process` and the watchdog's timer stack; Phase 1 re-ordered |
| 2026-10-02 | 1.1: engine registry (py, js, ts), executable lookup, version probes, `engine_available`, `requires:`/SKIP, the `v2 doctor` table |
| 2026-10-02 | 1.0 reviewed: 12 findings fixed with regression tests |
| 2026-10-02 | 1.2 + 1.3: the VEP/1 wire and sessions, tested with scripted workers in process and as real children |
| 2026-10-02 | Reviews of 1.0–1.3: 29 confirmed findings fixed or settled, each fix with a regression test |
| 2026-10-16 | Docs trimmed to the glue-language scope: `register_engine`, `v2 run`, `v2 doctor TAG`, check's inventory, the global flags, `~/.v2/config.toml`, the ts transpiler and smaller items cut; INTERNALS lost its decision log, salvage map and duplicated text; the code follows in the same change |
| 2026-10-24 | Docs review, 43 changes approved. Added: the 0.11 small standard library (docs only), built-in run engines (Phase 3), callable handles that cross engines, a generous `to_v2(h)` (was `value(h)`), `e.cause`, `V2Error` details in foreign code. Changed in code: `func` replaces `lambda`, `index_of` and `pop(i)` replace `find` and `remove_at`, Python 3.10+ and Node 22.13+ (one Node rule), `command` must be an array, canonical `V2_ENGINE_<TAG>` only, narrower path rewriting in `command`, `in` on a dict, positional `range`, dict keys holding handles; new static errors for unused expression values, chained `==`, code after a multi-line block's `{` and compiled-block directives. Spec fixes for in-block imports, ambiguity, mapping handles, JS constructors and compiled blocks using files next to the script; machinery cut before it was built; INTERNALS shortened |
| 2026-10-24 | `define_engine` added (DOCS 13.3, §17.2): a script declares its own custom engines without a `v2.toml`; built with Phase 3 |
| 2026-10-24 | ROADMAP checked against INTERNALS and DOCS: Phase 1 re-cut so each milestone can pass its own tests (V2 function stubs and `V2Error` into 1.4/1.5, named args into 1.6, cross-engine callable handles, leaks, idle callbacks and R54 into 1.7), Phase 2/3 items and citations completed, stale claims fixed; go-ahead for 0.11 and Phase 1 |
| 2026-10-24 | 0.11: the small standard library (`exec`, `script_dir`, the file and folder functions, `sleep`, `time`, `min`/`max`/`sum`/`abs`/`round`/`div`, `assert`, `print(stderr:)`, `split()`, `push(...items)`, `sort(key, reverse)`); a review found 12 issues, each fixed with a test (drive-relative and `%` program paths, cwd-relative paths, pipes serviced at once, tree kill) |
| 2026-10-25 | 1.4: the Python engine (`adapters/py.py`, blocks reached and loaded, values, V2 functions as stubs, `V2Error`, causes, coroutines, uncaught foreign errors printed with their class and causes); a review confirmed 34 findings, fixed with tests (error data with functions or handles through Python, a finalizer printing mid-send, replies that can't fail, handle counts given back, sys.path order, 8 causes, split UTF-8) |
| 2026-10-25 | 1.5: the JavaScript and TypeScript engine (`adapters/js.js`, one vm context per unit, Promises awaited for outermost requests, ts through Node's type stripping); the 1.4 lessons applied up front; a review confirmed 24 findings, fixed with tests (Node's fs shortcuts and `fork` past the stdio wrappers, `import()` without a flag, chunks splitting surrogate pairs, a Promise that can never settle, accessor globals like `crypto`, quoted missing exports, ts error codes) |
| 2026-10-25 | 1.6: handles (attributes, items, calls and method calls in one round trip, `len`, `str`, iteration with batching, `to_v2` with the key rule and hooks, JS `new` for constructors, bound methods, named args only with `kwargs`); a review confirmed 23 findings, fixed with tests (depth limits in `to_v2` and iteration replies, natives across JS realms, Map order, i64 keys, batching only for built-in iteration, batches that stop before a bad item, hook cycles, hints) |
| 2026-10-25 | 1.7: imports, packages and cross-language calls (`engines/imports.rs`: selectors, 13.3 resolution and its messages, `@import` binding with Proxies, module units for `py.x`/`js.x` with `*` and whole-module handles, routes, imports inside blocks with same-engine stubs and constants refused, the `v2` selector; callable handles cross engines as functions); a review confirmed 11 findings, fixed with tests that fail without the fix: names bound by `*` could be declared again, a worker started before its block's import checks, Windows `.\x.js` specifiers shared one unit, JS stubs broke `extends`/`instanceof`, a CommonJS module ran twice on a nested top-level await, a subpath missing from `exports` and a null module gave the wrong errors, a dead session said "cannot import packages", plus tests for `@js`/`@ts` selectors, leak releases reaching V2 and two 13.7 paths. Found while building: the JS idle-turn collection never freed stubs, since V8 keeps `WeakRef` targets until the job ends |
| 2026-10-25 | 1.8: errors and output across languages (`engines/traces.rs`: a worker error's frames mapped to `.v2` lines and columns and printed as 2.5 says, located at the innermost block frame with that block's tag as `e.lang`; a V2 error crossing foreign code keeps its frames with the foreign ones between; output order checked with stdout captured); a review confirmed 7 findings, fixed with tests that fail without the fix: TS strip errors past a block's first line lost their position on Node 24, JS syntax errors had no column, a V2 error first raised by foreign code lost V2's frames, Python compiler errors counted bytes, `<module>` was dropped for library frames, a huge column from a worker panicked the host, and frames went to the wrong block or line (shared lines across engines, U+2028 in JS, `@@export` lines) |
| 2026-10-25 | 1.9: the seed test, lines 1-111 of the old `test_engines.v2` ported as `tests/engines/py/seed_engines.v2` (15 checks, the missing-export check asserting 13.3 step 6's message) |
| 2026-10-25 | 1.10: the Phase 1 sweep: R01-R03, R11, R29-R31 and R33 got their tests (`tests/engines/{py,js}`), R42 its js part in `ts/strip.v2`; every R of 1.1-1.10 and the ch. 21 rows for bridged engines have tests; an audit confirmed 3 test gaps, all closed (a failing action block reached again, the idle turn after a call reply, the dead state after a startup timeout or exit 9009). Phase 1 complete on Windows and Linux |
| 2026-10-30 | Phase 2 paused for a redesign of language lifetime, exports and calls. Measured: unused languages cost nothing, a parked worker keeps everything at under 0.1 MB, V2 itself is about 15x slower than Python. Three review rounds (29 findings) moved the design back towards the existing rules: a language starts at first need, its top-level definition blocks and eligible imports wait in line, everything else acts as before. Compiled-only languages rejected. `@import { * }` removed; a cache hit touches no compiler. Spec updated; milestones 1.11-1.14 added |
| 2026-10-30 | 1.11: a language starts at first need. `Callable::Waiting` exists before its process does; one line in program order across languages holds top-level definition blocks and eligible `@import`s; `@import { * }` is gone. The review confirmed 22 findings with 5 root causes, all fixed: per-language lines ran blocks out of order, a block looked at its imports before the line ran, a failed line stored its error on the wrong block, a waiting `@import` saw blocks below it, and a name no block exported went unnoticed. A failure no longer stops the line. Also fixed, from Phase 1: a language refused at the depth limit could never start. A differential fuzz (each program against a copy that starts both languages first) gave 0 differences in 1,200 programs when blocks call only their own language |
| 2026-10-30 | 1.12: an idle worker gives back its RAM, and starting languages takes half the time. First Python block 181 ms to 79 ms, first Node block 92 ms to 42 ms: child start no longer snapshots every thread on the machine, the Store placeholder is remembered, and Node loads no lazy global until a block uses it. The review found 3 problems, all fixed: a trim stalled the watchdog, a worker with over 255 processes was never trimmed, and a replaced global became enumerable. Also fixed, older: `@export { * }` skipped a function named like a Node global |
| 2026-10-30 | 1.13: names go by position. `syntax/resolve` gives each scope a layout and each use a frame and slot; a body that needs no frame gets none; an empty slot falls back to the by-name walk, so behaviour is unchanged. `eval` and `exec` keep only the common cases, with an int fast path and arguments going straight into the frame. `fib(32)` 3.5 s to 1.23 s, 10M loop 3.2 s to 1.15 s: about 3x, short of the 5-10x estimated; link-time optimization and a smaller `Flow` gave nothing and were dropped. Old and new binaries gave byte-identical output on 3,000 random programs |
| 2026-10-30 to 11-03 | 1.14 sweep rounds 1-15: `tests/sweep/` written from DOCS, then hostile reviewers on snapshot binaries each round. Fixed with tests that fail without them, among many smaller ones: a frame cycle collector replacing per-call checks (closures over their own frame leaked up to 312 MB per 100,000 calls; INTERNALS 5.1), errors with no V2 call to attach to printed with the user's frames, a forked Python child closing the protocol, Node's console and writes kept in program order with Node's own semantics, a worker daemon hiding a crash, `exec` 141 ms to 1 ms on WSL, interrupts that keep what was printed, probe limits that follow `startup_timeout` |
| 2026-11-03 | The phase 0-1 audit: every R-test and ch. 21 row of Phases 0-1 has a test that checks what it says, and every DOCS example and promise was run on Windows and Linux. One wrong result (a dict key holding a non-callable foreign object overrode the dict method), five DOCS sentences fixed, 25 tests added for promises that held but had none; CI got Phase 1's columns |
| 2026-11-03 to 11-10 | Rounds 16-18 with oracle fuzzers written from the docs: the host language (62,500 programs, nothing found), values and errors across the boundary (a V2 error passing through JS came back altered; errors now count as a nesting level), traces and the waiting line (10: JS frames of a waiting request, a failed start's line, columns and carets), output order and modules (3: Python's search order across module folders, half characters held past a reply) |
| 2026-11-10 | 1.14 closed after round 18: every round still found something, lately rare edges. Windows: 232 unit, 318 `.v2`, 70 CLI tests; Linux: 230, 321, 75; clippy clean on both. Release numbers on 2026-11-10: `fib(32)` 1.30 s, 10M loop 1.04 s (3.5 s and 3.2 s before 1.13); first Python block 106 ms, first Node block 63 ms (every build since round 12 measures the same today, so it is the machine, not the code: 1.12 recorded 79 ms and 42 ms); an idle worker 19 MB (Python) and 52 MB (Node), 0 once parked, state kept. **Phases 0 and 1 complete**; Phase 2 is next |
| 2026-11-10 | A second review of Phases 0-1: processes stay the only transport (no embedded runtimes), DOCS 9.1's value model is the boundary type system (no new record or result types), no restart. Approved: a release gate before Phase 2 (the two quadratic operations, DOCS examples as tests, CI on Windows, Linux and the minimum versions, macOS on my Mac Mini, a README, labels on what isn't built; pushing `v2-reboot` for CI; merging and the `v0.1.0-alpha.1` tag after that, `old/` removed at the merge); VEP/1 reserves the `buffer` cap and tag and is frozen before Phase 3 invites adapters; Phase 2 order `extern`, C (gcc and clang, then `cl`), Rust, C++ last; Phase 3 starts with the adapter profile, a conformance kit and a Lua adapter, then the built-in run engines; `llms.txt` after the gate |
| 2026-11-11 | Release gate: everything but the merge is done. The first CI runs, and my Mac Mini, found what Windows and WSL couldn't: Node 22.13 reports TypeScript strip errors with a snippet and says nothing about which module awaited in a `require()` of a TLA graph (a CommonJS module ran twice), Python 3.10 has no columns, the CI runner is an Administrator, and on macOS the adapter's own folder stayed on `sys.path` (a symlinked temp folder). All fixed with tests; `s +=` and `dict.remove` are linear (9.8 s to 0.02 s, 14.2 s to 0.13 s); the DOCS examples run as tests; MIT license. Merging, removing `old/` and the `v0.1.0-alpha.1` tag are next |
| 2026-11-12 | `v2-reboot` fast-forwarded into `main`, `old/` removed (it stays in git history before this tag), the crate's version set to `0.1.0-alpha.1` to match the tag, CI green on `main`, tagged `v0.1.0-alpha.1`. Phase 2 is next |
| 2026-11-14 | Pre-publish, newcomer round 1: two fresh agents with only the README, on a fresh Ubuntu 24.04 (a new WSL distro, root only) and on Windows (a sandbox profile), about 400 scripts, no crash or internal error. Fixed with tests: the README couldn't teach a program of one's own (a fourth example, a Python/JavaScript table, packages on Ubuntu/Debian, installer settings, exact uninstall lines); V2 functions passed to JavaScript's `map`/`forEach` failed on the extra arguments (now dropped, as JS does); `v2 x.v2 | head` ended with an IOError, and a printing block never stopped (a closed pipe now stops the run quietly, exit 141; other failed writes keep their IOError); `v2 data.csv` read 18 MB into 925 MB of RAM (refused); a V2 variable inside a block, Python/JavaScript habits, f"{x}", `@import x from`, missing packages, `npm.x`, curly quotes and no-break spaces got no hint; temp folders of killed runs stayed; the default Windows build needed VCRUNTIME140.dll (releases link the C runtime in); install.sh installed a binary before checking it ran; `/bin` and `/usr/bin` probed twice; a Linux build on Ubuntu 24.04 needs glibc 2.39 (releases build on 22.04, and the workflow checks it). Not decided yet: `#!` lines and static members of imported classes (both agents met them) |
| 2026-11-14 | Pre-publish, newcomer round 2: two new agents on new sandboxes (another fresh Ubuntu 24.04 distro; a Windows profile under a folder named `win2 ü`), no crash or internal error, about 40 findings. Fixed with tests: an activated virtual environment's `python` lost to a system `python3` (PATH is now searched folder by folder); a Node.js that fails to start (a missing libatomic) looked "not found", doctor didn't say where an old or broken program was, and Node 23.1 was called "too old"; in `v2.toml` a `command` string with a path with spaces was split, `~/` wasn't the home folder, and `venv = .venv` got no hint; a missing folder in the script's path, `-h`, `error("text")`, `input()` after a Windows PowerShell pipe (a BOM), the caret under wide characters, a script at a drive's root; hints for `import numpy`, `from x import y`, `lambda`, `print "x"`, a quoted selector, a type annotation, `js.date-fns`, backticks, `open()`, `sorted()`, `str.join`, and `@import` from a label with no exports. The installers: bash login shells (and zsh in ssh commands) didn't get the PATH line, a second install folder got none, fish set a universal variable, `V2_NO_MODIFY_PATH=true` was ignored, `~` and relative paths, a folder that is a file, a second upgrade while an old v2.exe still ran failed, "works in this window" was wrong when run as a file, and archives now unpack into one folder; the new `tests/install/paths.{sh,ps1}` (run by release.yml) then found that a home folder with a space broke install.sh's PATH lines. The README: installing from downloads, Windows Python and venv commands, npm names, more table rows, cron/ssh, libatomic, `npm.ps1`, stdin and handle limits, and an uninstall that never deletes a whole `V2_INSTALL_DIR`. Windows: 248 unit, 329 `.v2`, 76 CLI tests; Linux: 246, 332, 82; clippy clean on both. Kept as specified: SIGTERM exits 130, cross-language nesting stops at 64 |
| 2026-11-14 | Review of round 2's fixes (two finders, a refuter each): 19 findings, 15 confirmed, each fixed with a test that fails without the fix. Hints: `@import mean from stats` suggested a Python module `py.mean`, `import dayjs from "dayjs"` led to pip, dashed names stopped at a digit or keyword (`js."utf"` for `utf-8-validate`); `v2.toml`: a command string kept `/usr/bin/env python3` as one program and kept quotes around a path, and the quotes hint swallowed a `# comment`; doctor: "(see why below)" pointed up, a broken row could name a Store placeholder, a configured command with a space wasn't quoted; carets missed under ✅, ⭐ and combining marks; install.sh: an archive for another computer said "has no v2 in it", a startup file it couldn't write was reported as already set, a commented-out line counted as present, `dir/` and `.` weren't normalized, a folder named `v2` swallowed the binary; README: a Windows path PowerShell can't run. The first release run of `tests/install/paths.sh` failed on two of the test's own assumptions (fish 3.3 in the C locale; macOS's sh sets SHELL), fixed and checked on Ubuntu 22.04 with zsh and fish and on my Mac. Windows: 248 unit, 329 `.v2`, 78 CLI tests; Linux: 246, 332, 83; clippy clean on both |
| 2026-11-15 | Pre-publish, newcomer round 3: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox named `round 3 (ü)`), about 500 actions, 37 findings, no crash or internal error. Fixed with tests: on WSL a script with a block spent 0.3 s per language looking in dozens of Windows PATH folders (the search now stops at the first usable program: a one-line `@py` block 333 → 36 ms); `[engines.node]` and `[engines.python3]` were silently ignored; a venv naming its python, or a misnamed venv, got the wrong advice; Explorer's "Copy as path" quotes in a command; `V2_ENGINE_PY="py -3"`; the Store placeholder as a command; a missing libatomic got the generic install line; Node 23.1 showed as `old` and its skip twice; `read_file` kept the BOM of PowerShell's `Set-Content -Encoding utf8`; encoding errors from `read_file` and `input()` said nothing about what to do; a `\n` in a Windows path garbled the message; a folder read as "Access is denied"; invisible characters didn't show in lists; a syntax error in an imported file showed without its line or hint; hints for `raise`, `throw new`, `except`, `a if c else b`, `func f(x) => …`, `process`, `sys`, `Math`; `sys.exit(3)` now names V2's `exit(3)`. Installers: a folder name with `"`, `$` or a backtick broke the startup files; a folder already on PATH was added again, and bash got the folder two or three times; fish ignored `XDG_CONFIG_HOME`; an update into another folder didn't mention the v2 the terminal runs; Ctrl+C left the temp folder; `V2_VERSION=latest`; an unchecked damaged archive said to build from source; `v2.exe.old` stayed without a word; archives stored the builder's uid. README: V2's own functions, `e.message`, other `.v2` files, statement lambdas, update and uninstall steps, PowerShell 5.1 pipes, Python's UTF-8 mode, programs a block starts print to stderr (DOCS 4 says why), the nearest `v2.toml`. Kept as specified: `7 // 2` is a comment; every stop signal exits 130 (the help now says so). Not V2's: the round's Linux binary was a local build that needs glibc 2.39 (release builds are checked against 2.35). Windows: 249 unit, 330 `.v2`, 81 CLI tests; Linux: 247, 333, 86; clippy clean on both |
| 2026-11-15 | Pre-publish, newcomer round 4: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox named `round 4 d'Été`), 42 findings, no crash or internal error. Fixed with tests: a syntax error in a Python, JavaScript or TypeScript file an `@import` loads pointed at the `@import`, not at the file's line (now its own file and line come first, a TypeScript file's frames say `in ts`, and Python's import machinery and V8's `Module.` prefix are left out); Python's `n // 2` quietly meant `n` (now an error that points at `div(n, 2)`); a no-break space pasted into a Python block's indentation was reported on another line; `import "./util"` without `.v2`, `.v2` files named like packages (`from "./util.v2"`, `js."./util.v2"`, JavaScript's own `import … from "./util.v2"`) and a Python decorator named `export` got no advice; operators on handles and `to_v2` failures now say what to do instead; an imported function's own properties (`dayjs.extend`, `_.chunk`) and a module that is one function (`lodash/chunk`) point at the module form; `read_file("data.csv")` run from another folder points at `script_dir()`; `exec("git status")` shows the list; `json`, `os` and `env` habits; a script run through a symlink read the link's folder's `v2.toml`; a venv given with `..` was shown with it; a missing `TMP` folder didn't say which variable to fix (doctor notes it now); `V2_ENGINE_PY` naming a folder; a `py` launcher with no Python left counted as broken, not missing; "no version" didn't say what the program printed; a home folder that doesn't exist got a cache; `v2 -` and `v2 --`; Node advised `"type": "module"` for a TypeScript file that imports another, which would break the CommonJS files there. Found while writing the spec: a form feed in a Python block's indentation, which Python takes, was refused. README: V2's file and system functions, `map`, slices, f-string formats, multi-line strings, imported `.v2` files are a snapshot, TypeScript files and limits, when packages load, cmd's code page, a minimal Linux (no `sudo`, `xz-utils`), known limitations (handles, callbacks only during a call, JavaScript's event loop, each block's own variables, Ctrl+C and `finally`). Kept as specified: `v2 check` stops at a file's first error; `exit(256)` wraps on Linux and macOS (DOCS 3.11 says so). Windows: 249 unit, 335 `.v2`, 84 CLI tests; Linux: 247, 338, 90; macOS: 246, 338, 87; clippy clean on Windows and Linux |
| 2026-11-15 | Pre-publish, newcomer round 5: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox named `раунд 5 日本`, outside the ANSI code page), about 440 actions, 41 findings, no crash or internal error. First, CI's minimum-versions job (Node 22.13) found that importing a `.ts` file relied on Node 22.18's default: older Nodes now get `--experimental-strip-types`, with its startup warning off, and a `.ts` file's syntax error is placed there too (checked on Node 22.13 in WSL). Fixed with tests: a large value sent to JavaScript took time in the square of its size (60 MiB: 13.6 s, now 0.3 s); a block's output to a file or a pipe waited for the call's end, and was lost if V2 was killed; `v2 x.v2 | head -1` ran the rest of a script that prints and sleeps; a `numbers.py` or `json.py` next to the script silently lost to the module Python already had, and two folders' modules of one name collided in silence (both now an ImportError naming both files, DOCS 7 changed); `[engines.pyy]`, `[engines.Python]`, and `[python] venv` beside `[engines.py] command`, configured nothing without a word; `V2_ENGINE_PY` naming a venv got a path that doesn't exist; a forgotten `@import` gave a bare NameError (now it names the block that exports the name), and `from py` didn't point at `@py`; a misspelled imported name gets a did-you-mean (`meen`: `mean`); a thrown JS object showed as `[object Object]`, an uncaught JS exception had no label, `process.exit` didn't point at `exit(n)`; a block's classes showed as `__v2_0_38.Counter`; doctor's Linux line said `sudo apt … / sudo dnf …` even as root on Ubuntu; `input()` kept one of PowerShell 5.1's two BOMs; `V2_ENGINE_PY` with a trailing space; `remove_file` on a folder said "Access is denied"; a script that isn't UTF-8 was placed at 1:1 and didn't say what it probably is; a configured engine that is too old was worded unlike one on PATH; code after a multi-line block's `{` got the closing-brace error. README: root without `sudo`, WSL's downloads folder, no `nano`, `${x}` without the `f`, `sleep(seconds)`, the one format, block layout and parentheses, `({a: 1})` in `@js`, when packages load, another shell after installing, Set-Content's encoding, async JavaScript, V2 errors in Python and JavaScript, callbacks as they really behave, each `@js` block's own realm (`instanceof`; documented in DOCS 5 already), `exit()` and `finally`, temp folders of killed runs. Not done, nits the docs cover: a decorator's bare SyntaxError (the FAQ lists decorators), the KeyError for an imported file's `_name` (the README says `_` names aren't imported), `print` in a `@py` block about 20 times slower than plain Python's when redirected. Windows: 250 unit, 340 `.v2`, 86 CLI tests; Linux: 248, 343, 92 (the `.v2` tests also on Node 22.13); macOS: 247, 343, 89; clippy clean on Windows and Linux |
| 2026-11-15 | Pre-publish, newcomer round 6: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox named `r6 🚀 OneDrive - Contoso`), about 400 actions, 43 findings, one major, no crash or internal error. Fixed with tests: Python's `//` after a call, an index, a member or parentheses (`len(xs) // 2`) still quietly began a comment (the major one); `exec` output from Windows console programs lost its non-ASCII text (now read in the console's code page); an error a worker printed with no call to raise it in (a JS timer's, a Promise nobody waits for, a Python thread's) left exit code 0 (now 1: `out` frames mark such text); `v2 doctor` said ready for a Python that couldn't start (`PYTHONHOME`, `PYTHONPATH` and `NODE_OPTIONS` are named in doctor's notes and in the startup crash); install hints blamed the wrong name for a submodule, an npm subpath or a typo, and missed a `.venv` V2 wasn't using; `import "./data.csv"` was parsed as V2; `py."./helper.py"`, a typo in `@export`, a `_name` of an imported file, `map`, `list`, `enumerate`, `zip`, `parseInt`, `floor`, `xs.find`, `d.set`; `\u` and `\x` in Windows paths; the `{name}` f-string message read like a warning; file and folder mix-ups in the OS's words; a `.bat` under a `%` path; `V2_ENGINE_PY` with a spaced path and arguments; "a newer JavaScript"; a script named `-dash.v2`; two `install.ps1` messages. README: a short list of V2's functions, methods and syntax (binary files, `exec`'s `input:`, `sort(key:)`, `filter`, `lines`, `?.`, `??`, `**`, the fence form, …), when packages load, npm in Windows PowerShell, cron and the engines, `V2_ENGINE_PY` in PowerShell, deep values, errors V2 can't raise, an empty `~/.zshenv`. Not done, documented instead: a cap on `exec`'s output, `exit()` codes past 255, `v2 check` of tags and labels, hints for decorators and object literals in blocks. Windows: 251 unit, 344 `.v2`, 89 CLI tests; Linux: 249, 347, 94 (the `.v2` tests also on Node 22.13); macOS: 248, 347, 91; the installer tests on all three; clippy clean on Windows and Linux |
| 2026-11-15 | Pre-publish, newcomer round 7: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox whose home folder alone is over 200 characters), about 450 actions, 39 findings, four major, no crash or internal error. Fixed with tests: on Windows, blocks and the installer failed under a temp folder past about 200 characters (the run folder is now made by its `\\?\` path and used by its 8.3 name when its files wouldn't fit; `install.ps1` unpacks only `v2.exe` into a short folder and runs it by its 8.3 name; both say when a folder is too long); `multiprocessing` with spawn or forkserver and a block's function hung, naming an internal module (each child now says why and what to do, and so does a pickle of another run's block class); the Store's `python.exe` outside `LOCALAPPDATA` counted as a broken Python (a simulation artifact, made sturdy); a script's `if __name__ == "__main__":` in a block quietly ran nothing (now an error at that line); JavaScript timers and promises still waiting at the end never ran (now they do, within the grace second, as Python's threads); `@js { {a: 1} }` was quietly 1; TypeScript files' own `./x.js` and type imports, a misspelled Python module, `class`, `switch`, block args that are expressions, `~`, `%VAR%` and `$env:` in paths, `%VAR%` in `V2_ENGINE_*` and `v2.toml`, a venv's `bin` folder, `dir`, `cd` and `copy` in `exec`, `remove_file` on a folder, a `list_dir` name that isn't UTF-8, too-large and surrogate MarshalErrors, a duplicate JavaScript trace line, doctor's table with a long path (COMMAND is now last) and ts's notes, `V2_VERSION` with `V2_ARCHIVE`; and CI's UTF-8 console code page in `exec_windows.v2`. README: shell recipes, `sort` returning null, `round`, escapes, BigInt and key order, `.venv\Scripts\python -m pip`, `V2_ENGINE_PY` in PowerShell, a Node 22 route for Ubuntu, TypeScript imports, the multiprocessing limit, timers at the end, modules in the project folder, imports inside blocks, `DOCS.md` in the archives. Windows: 255 unit, 351 `.v2`, 92 CLI tests; Linux: 252, 354, 97 (the `.v2` tests also on Node 22.13); macOS: 251, 354, 93; the installer tests on all three; clippy clean on Windows and Linux |
| 2026-11-15 | Pre-publish, newcomer round 8: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox named `r8 Données & Co (2026)`, for a cmd.exe user), both now with the archive's DOCS.md, about 470 actions, 31 findings, none major, no crash or internal error. Fixed with tests: Ctrl+Z stopped v2 but not its workers or `exec`'s children (now the job stops and goes on as a whole), and time stopped (or asleep) counted toward `call_timeout`, killing the engine on `fg` (the clock skips it now; macOS's `waitid` reporting a continue as an exit is fixed too); a V2 function imported into JavaScript with `from v2` didn't drop extra arguments as a passed one does; `exec`'s Python children wrote the ANSI code page (`café` came back as `cafÚ`, CJK crashed them: now `PYTHONIOENCODING=utf-8` unless set); round 7's module did-you-mean suggested `runpy` for `numpy` (now one edit, six letters or more); run folders of killed runs stayed when Windows gave their pid to another program; suggested commands didn't quote `R&D`; `import "./lib"` on a folder said "Access is denied"; `define_engine`, `@r` and `[engines.r]` didn't say custom engines aren't here yet; `e.hint` (new) lets a program that catches an error show its hint; and messages and hints for `to_v2` of a date, a file or input that isn't UTF-8, `json_parse` of a big integer, `f"{x:.2f}"`, `xs[::2]`, `[0, ...a]`, `{1: "x"}`, a variable named `str`, a JS last line that joins the one above, decorators in `@ts`, an import-only npm package, a missing `sub/x.v2`, a dangling symlink, an unset PATH, Node given as Python. DOCS.md's first example runs and links to GitHub; README: `Get-Content -Encoding UTF8`, `sudo` as root, the Node route per shell, when definition blocks run, `sys.argv` in blocks, renaming and copying files, printing a lot. Documented instead: a closed stdout drops output, as Python's `print` does. Windows: 258 unit, 355 `.v2`, 93 CLI tests; Linux: 255, 358, 100 (the `.v2` tests also on Node 22.13); macOS: 254, 358, 96; clippy clean on Windows and Linux |
| 2026-11-15 | Pre-publish, newcomer round 9: two new agents (another fresh Ubuntu 24.04 distro, root only; a Windows sandbox named `r9 team tools`), each building tools for a team (a log analyzer over a million lines, an HTTP checker, a pandas report, a backup script). One major finding, no crash or internal error. Fixed with tests: `make_dir("~/out")` made a folder named `~` here, which a later `rm -rf ~` would follow home (a path that starts with `~` or `$HOME`, `%USERPROFILE%`, … is now refused with what to write, `./~` for a real one); a line printed just before a long V2 computation waited in the buffer when stdout was a pipe or a file (a thread writes it 100 ms later now); `exec` said only "not found on PATH" for a program in the current folder, gave the OS's words for a `.ps1` or `.py` file, a folder and a batch argument with a line break, and returned UTF-16 output (`cmd /u`, `wsl --list`) as NULs; `@import { k } from v2` of a `let` that holds data gave the block a fake function; a sort key that changed the list lost its changes (a `ValueError` now, as in Python); `f"${n:.2f}"` changed the digits of ints past 2^53; a name used before its `let` said only "is not declared" (now `used before its let on line 12`), and one-letter names got a did-you-mean for any other one (`y` → `f`, now none); and messages and hints for a CSS `@import` in a block's string, `x.upper` without the call, `2 ^ 3`, `if x = 2`, JavaScript's bare `{ }` block, `{from: x}`, a named argument already given, an ES module's default export (`chalk.red`), a nested Promise, a venv whose Python was upgraded away or set to `""`, a missing folder or a file in the way, `v2 check` stopping at a file's first syntax error, doctor with PATH unset or only a broken Python. Docs: README `args().get(0, …)`, list `get`, when packages load, `$SHELL`, `.default`; DOCS `f"{{name}}"`, keyword keys, `read_file` of a file that isn't UTF-8, how `exec` finds programs and runs scripts, `@@import` for lines in strings, what a failed block raises again, `define_engine`, `exit`'s range. Windows: 261 unit, 357 `.v2`, 95 CLI tests; Linux: 259, 360, 102 (the `.v2` tests also on Node 22.13); macOS: 258, 360, 98; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 10: two new agents (another fresh Ubuntu 24.04 distro, root only, as a JavaScript and TypeScript developer who writes shell scripts; a Windows sandbox named `r10 dåta+analysis`, as a data analyst with pandas, openpyxl and matplotlib in a project venv). Two major findings, no crash or internal error. Fixed with tests: two loop variables over a pandas Series gave positions, and `for k, v in h.items()` each pair's index and the pair, silently (now a Python object with `items()` gives keys and values, and `.items()`, `.iterrows()` and `.entries()` loops are a TypeError that says what to write); `[python] venv` set to a conda environment or a Python installation suggested running `-m venv` over it (now it says what that folder is and what to write, and `-m venv` is never suggested into a folder that holds anything); `write_file("/dev/stdout", …)` came before what `print` wrote, and with `> file` started the file over (now it goes through V2's own stdout); `exec(["cmd", "/c", "…"])` broke on quoted paths, as Rust quotes for a program (now the command line goes to cmd.exe as written); a missing `.bat` wasn't an IOError; a foreign exception's own fields were lost (now `e.data`: Node's `code`, the n of `process.exit(n)` and `sys.exit(n)` as `exit_code`, an OSError's `errno` and `filename`); `to_v2` of a block's JS date gave the wrong advice, and typed arrays stayed handles (now lists); V2's own words couldn't name an argument (`df.agg(func: "sum")`) or a dict key (`{from: 1}`, as JavaScript allows); and messages and hints for `UnicodeDecodeError` in a block (Python's UTF-8 mode), a date-keyed Series in `to_v2`, a `Decimal` in `float()`, `int()` and `:.2f`, `input()` from a file that isn't UTF-8, `read_file`'s advice (now `e.hint`), a handle operation's example (now that operation, in the handle's language), `venv_dir`, `count = 1` suggesting `round`, `xs.remove`, `count`, `clear`, `s.ljust`, `d.keys` without the call, `??=`, `elsif`, `:=`, `@export { show as pyshow }`, `@export { * }` leaving out a `const`, `@import py.os as os` in a block, `@py(class: 1)`, a `pathlib.Path` as a path, `json_parse("")` and a lone surrogate, `nope.v2` suggesting `tour.v2`, an error at the end of the file. Docs: README conda, the loop row, keyword argument names, cmd's quotes, all of stdin and bytes to stdout, Node.js on Linux from the not-found entry, npm in WSL; DOCS keys and names, a block's own working directory, `e.data`, typed arrays. Not changed: `to_v2` of a frame far over 64 MiB still converts before it refuses (minor), and block output to `/dev/null` is slower than to a pipe (nit). Windows: 262 unit, 361 `.v2`, 96 CLI tests; Linux: 260, 365, 104 (the `.v2` tests also on Node 22.13); macOS: 259, 365, 100; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 11: two new agents (another fresh Ubuntu 24.04 distro, root only, as a system administrator: cron-style runs, signals, a monorepo, the usual tools; a Windows sandbox named `r11 OneDrive - Jörg`, as a beginner with Notepad, pasted examples and first mistakes). Two major findings, no crash or internal error. Fixed with tests: an interrupted run exited 130 like any program, so one Ctrl+C didn't stop a shell loop of v2 runs and SIGTERM looked like a failure (on Linux and macOS v2 now ends by the signal it got once it has cleaned up); `@import { add } from js.helpers` with the script's own helpers.js said `npm install helpers` (now the file's path form, and never `npm install x.js`); `install.sh` run again in a terminal that had `~/.v2/bin` on PATH didn't restore deleted startup lines; a failed definition block reached again raised its first error instead of DOCS 4.3's `ImportError … failed to load`; `to_v2` of a big DataFrame took gigabytes before refusing (now refused by its size first); `venv = "~/x"` with HOME unset meant a folder named `~`; and messages and hints for a function a block defines but doesn't export, a local `statistics.py` hiding Python's own, a `v2.toml` section and key on one line or a key outside its section, unterminated strings (a curly quote, an apostrophe, a path's `\"`), text from `input()` used as a number, V2's builtins used in a block, a venv whose Python was uninstalled, a non-UTF-8 name in `list_dir`, `input()` at its end, a float index, `args()[0]` with none given, capitalized keywords, tuples, comprehensions, `let a, b = …`, `return 1, 2`, `let if`, a bare `{ }` block, Markdown fence lines, Ctrl+Z, Notepad's hello.txt, a block closed on its last code line, a missing npm package for a shared module, doctor under cron's PATH, a Latin-1 file on Linux (`iconv`). Docs: README two-line v2.toml examples, `js.helpers` means a package, `range()`, `int(input())`, a block ending in a statement, programs started by exec have no terminal, background jobs, `sh -c` with arguments, the exit status; DOCS symlinks and `script_dir()`, `write_file` isn't atomic. Not changed: `#!` lines (not decided yet), one npm package loaded per run across projects (DOCS 7), `exit(256)` is 0 on Unix (its low 8 bits, as documented). Windows: 264 unit, 364 `.v2`, 97 CLI tests; Linux: 262, 368, 105 (the `.v2` tests also on Node 22.13; installer tests on Linux and macOS); macOS: 261, 368, 101; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 12: two new agents (another fresh Ubuntu 24.04 distro, root only, as a data engineer: an ETL pipeline split into modules over 3 million rows, with a Python generator, TypeScript validation, sqlite and a local HTTP API; a Windows sandbox named `r12 web dev (Zoë)`, as a web developer: an HTTP server in a `@js` block, fetch, TypeScript, ESM and CommonJS packages, npm scripts through exec). Two major findings, both docs, no crash or internal error. Fixed with tests: a `@js` server whose handler called V2 after the call returned said only "called outside an active V2 call", with a doubled `Error:`, once per request (now why and what to do, once, then one note); a local ES module under the `"type": "commonjs"` that `npm init` writes gave a bare `Unexpected token 'export'` (now a hint naming that package.json); on Windows `input()` from a pipe was taken for a file; `V2Error.stack` in JavaScript and its Python traceback showed the adapter's temp files (now its V2 type, where V2 raised it and the caller's frames); a datetime, Date or Decimal handle passed on said to use `to_v2`, which can't convert them (now the block that can); `apt install` advice for root without `apt update`; list_dir's hint for a non-UTF-8 name, whose code didn't run; and hints for `js.util` with a util.js next to the script, `ts."./money"` without its extension, a package's object imported in a block, `exec(..., env:/cwd:)`, `/dev/stdin` on Windows, a tool in `node_modules/.bin`, an async generator in `for`, `if (x) print(x)`, `await`, `${x:>5}`, UTF-16 without a BOM, a `.py` helper in a subfolder, a JavaScript line in a block that continues the one above, `v2 doctr`. Docs: README async FAQ (a V2 function JavaScript calls can't wait on async JavaScript), what Ctrl+C or a kill loses (buffered file writes, `atexit`; `exit(n)` ends engines cleanly), a handle is never `==` a number (a Decimal from a database), dotenv and `os.environ` stay in their language, cmd's `set "X=1"`, `"type": "module"` for your own ES modules, `py.stages.clean`, `apt update` on a fresh system, Node's PATH line in `~/.bashrc` too; DOCS 17.6 an HTTP server in a block, a timeout you can retry. Not changed: `handle == 0` stays `false` (DOCS 3.4: values of different types are simply not equal). Windows: 264 unit, 371 `.v2`, 98 CLI tests; Linux: 262, 374, 106 (the `.v2` tests also on Node 22.13); macOS: 261, 374, 102; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 13: two new agents (another fresh Ubuntu 24.04 distro, root only, as a backend developer gluing Python and TypeScript: objects and callbacks both ways, long-held handles, memory over long loops, errors across three languages, the nesting limits, every "Not built yet" feature; a Windows sandbox named `r13 Klasse 7b – Übungen`, as a teacher preparing beginner exercises: 110 mistake scripts, German text, a folder of submissions checked in loops). Two major findings, both from the Windows agent; the Linux one found none, and neither met a crash or internal error. Fixed with tests: "this expression's value is not used" now hints by the line's shape (a function's last line: return; a bare name: call it; `i + 1`: `i += 1`) instead of "assign it with let", which in a loop gave a `let i = i + 1` that never ends; such a `let` in a loop body for a name declared outside it is now a static error, so `v2 check` finds it; a name used after the loop, if or function that declared it says so instead of "did you mean 'sum'?"; a null operand or index says where the null came from (a function without return, the end of input, `sort()`); `int()` and `float()` of "13.5", "3,7", "13 Jahre", "", "0x1F" and null; `for i in range(n)` makes no list, and `range()` lists and `*` repetition past 100,000,000 items or 1 GiB are refused instead of taking the machine's memory; a `:` in a Windows file name, which wrote a hidden stream; a user's random.py hiding Python's own module in a block's import; a Python object returned to JavaScript said to use `to_v2`; and hints for `1.000.000`, `2,50`, `×`, `÷`, `elif` or `else` without `if`, a second `else`, `while {`, `func hallo {`, `quadrat(x) {`, names with a space or `-`, `for i in 10`, `xs + 3`, `"ab" * 2.5`, `xs.slice`, a dict's missing key or method, mixed tabs and spaces (now said in words), `exec("dir")`, `v2 check -entwurf.v2` as PowerShell splits it, a `.py` helper in a folder above, did-you-mean ties (`stats`, not `star`), doctor notes for custom engine tables, Node's duplicate ES-module warning, the joined-line hint said twice, install.sh's "the downloaded v2" for a local archive. Docs: README troubleshooting for comparing `input()` with a number, random numbers, a time limit for a program, checking a folder of scripts, where DOCS.md is, npm 11's `"commonjs"`; DOCS string order, a JavaScript caller with fewer arguments, the loop `let` rule. Not changed: `v2 check` still doesn't look for undeclared names (README's known limitation; a static NameError would also stop a script whose typo sits in a branch never taken: not decided yet). Windows: 264 unit, 377 `.v2`, 100 CLI tests; Linux: 262, 380, 108 (the `.v2` tests also on Node 22.13; installer tests on Linux and macOS); macOS: 261, 380, 104; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 14: two new agents (another fresh Ubuntu 24.04 distro, root only, as an operations engineer on locked-down machines: C and Latin-1 locales, HOME unset or read-only, noexec and full temp folders, `ulimit -v`, `-n` and `-f`, no terminal, a read-only project; a Windows sandbox named `r14 Ömer's Hausaufgaben`, as a 14-year-old beginner writing a quiz, a guessing game, a shopping list and a text adventure, fixing each mistake only from the messages). One major finding, from the Linux agent; none from the beginner; no crash or internal error. Fixed with tests: `install.sh` on a server whose /tmp is mounted noexec said to build from source (it now runs the copy it puts in the install folder, and names an install folder mounted noexec); under `ulimit -v` the 256 MiB interpreter stack couldn't be reserved, so even hello.v2 failed (64 and 16 MiB are tried); a write past `ulimit -f` killed v2 with SIGXFSZ (now an IOError); a menu loop that never checks `input()` for null spun forever once the input ended (the 1000th null in a row is an IOError); a constant imported into a `@js` block before its block ran printed V2's own code; `NODE_OPTIONS=--experimental-default-type=module` broke the JS worker (now `js.cjs`); `PYTHONINSPECT` ended runs with a traceback; and hints for a null from `getenv`, `.get()`, a block or a builtin, a missing key or index, `random`, `randint`, `math`, `sqrt`, `datetime` and `time.time()`, short names two edits away (no longer suggested), the file's own names declared further on, a `}` missing before `else`, a script name with a space, `js.@scope/name` unquoted, `@import *`, `write_file` of a list, Python's string methods, a string's character assigned, the exact pip command for a venv, a folder with only hello.v2.txt, a deleted current folder, a full TMPDIR, TMPDIR on a Windows drive in WSL, a python3 that never answers `--version`, too many open files, a decorator in the middle of a `@ts` line, install.sh's wording for unwritable startup files. Docs: README for locked-down machines (noexec, memory limits) and UTF-8 whatever LANG says; DOCS `startup_timeout = 0`. Windows: 264 unit, 383 `.v2`, 101 CLI tests; Linux: 262, 386, 113 (the `.v2` tests also on Node 22.13; installer tests on Linux, the noexec ones as root in a throwaway distro, and on macOS); macOS: 261, 386, 106; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 15: two new agents (another fresh Ubuntu 24.04 distro, root only, as a meticulous reviewer testing every sentence, example, quoted message, limit and default of README.md and DOCS.md; a Windows sandbox named `r15 دفتر İstanbul 📊`, as a data journalist cleaning CSV and Excel files in Turkish, Arabic, Hebrew, Chinese and emoji, comparing text handling across V2, Python and JavaScript, and charting with matplotlib). One major finding, from the Windows agent: `@js { {şehir: 1} }`, an object literal with a non-ASCII key, silently gave the value instead of the documented error (any JavaScript identifier now counts, and a block whose last line is one, after a statement, is refused too); no crash or internal error. Fixed with tests: a signal that lands as `exec` or a worker's answer returns (`kill $PPID`, `os.kill(os.getppid(), SIGTERM)`) let the next statements run, a `write_file` too (checks after each, and on Unix only the interpreter thread takes the interrupt signals, so the handler has run before the call returns: without that, 3 runs in 40 under load printed the next line); under `ulimit -v` a 256 MiB stack left too little heap, so deep recursion ended in an abort (`memory allocation of 104 bytes failed`, exit 134): no stack above a quarter of the limit, and the depth error says a memory limit shortened it; a Python warning about a call from V2 named the adapter's temp file; a `@py` block used as a value whose last statement is a `with`, `for` or `if` gave null; a `math.py` (or another module built into Python) next to the script was silently ignored; `for a, b in c.most_common()` gave index and pair; `lines()` didn't split an old Mac file's lone `\r`; lists showed no-break and other spaces as plain spaces (now `\u{a0}`), and the error caret was off after a zero-width joiner; `exists("~/x")` was silently false (now refused as in the other file functions), `make_dir("")` made nothing silently, NULs in `exec`'s argv and `getenv`'s name gave raw messages; `getpass` in a Unix block warned about echo and printed its prompt before failing; install.sh showed the shell's raw `Permission denied` before its noexec line; and hints for `int()`/`float()` of `1_000`, `1 000`, `1.234,56`, `1.000.000` and non-ASCII digits, the code page of the Windows that saved a file (`cp1254` on a Turkish one, not always cp1252), `df.loc[r, "col"]` in V2, a script in the current folder that isn't marked as a program, a probe timeout under a `startup_timeout` below 10 s, `v2 check`'s note on a file with a syntax error. Docs: DOCS what a character is (code points, no normalization, JavaScript's UTF-16 lengths, case and order without a locale), small floats in exponent form, custom-engine tables not checked yet (Phase 3), `exists` and empty paths; README a memory-limit entry of its own with measured numbers, a multiprocessing `Pool` that hangs, code pages, the Windows venv `v2.toml`. Round 14's CI failed on Windows: two config unit tests shared a temp folder name and raced (renamed). Not changed: a closed stdout (`>&-`) is `/dev/null` to Rust's runtime, as to Python, so output is dropped with exit 0; a missing name of a Python module keeps the documented wording. Windows: 264 unit, 390 `.v2`, 101 CLI tests; Linux: 262, 394, 115 (the `.v2` tests also on Node 22.13; installer tests on Linux, the noexec ones as root in a throwaway distro, and on macOS); macOS: 261, 394, 108; clippy clean on all three |
| 2026-11-15 | Pre-publish, newcomer round 16, the last (later rounds found mostly polish, about one major each): two new agents (another fresh Ubuntu 24.04 distro, root only, as a DevOps engineer: pipelines between v2 runs and other tools, a 200 MB file and a million lines through `input()`, exit codes under `set -e`, `env -i`, 50 runs at once, `timeout`, stop and resume; a Windows sandbox named `r16 Mods [beta] 100% Ελλάδα`, as a game modder passing functions, classes, generators, async functions, errors, dates, big ints and nested data between Python, JavaScript and TypeScript, with ESM-only npm packages, Express and a local HTTP server). One major finding, from the Linux agent: `read_file("/dev/stdin")` after `input()` reopened the path, so from a pipe it lost what `input()` had buffered and a redirected file was read again from its start (it now reads V2's own stdin on). No crash or internal error. Fixed with tests: V2 functions in JavaScript had `length` 0 and in Python the signature `(*args, **kwargs)`, so Express never called a V2 error handler and `curry` called at once (the `fn` tag now carries the parameters); glibc's per-thread malloc arenas used up a `ulimit -v` limit (CI's red round-15 run: one arena under a limit, so even 30 MB ends deep recursion in V2's error); install.ps1 run as a file from a folder with `[ ]` resolved relative paths against `$PSHOME`; a script in a folder whose name isn't UTF-8 ran with a `script_dir()` that doesn't exist; and hints for a big int passed to another language (to_v2 can't take it either: pass it as text), TypeScript's `<T>x` cast, an ES module importing from a sibling file that package.json makes CommonJS, a V2 function or an imported name used in a block, a block above its `@import` but in an `if` that didn't run, a script name split at several spaces, `exec` with PATH unset or `python` where only `python3` is, an engine not found with PATH unset (no install line), Node.js crashing at startup under `ulimit -v`, a venv naming a file that isn't a Python, "an `if` statement". Docs: a block ending in `with`/`for`/`if`/`try` whose value is used is an error (README, DOCS 4.5), `read_file("/dev/stdin")` reads the rest of stdin, `exec` and batch files with `%`, `int`/`float` and spaces, exponents, `inf`, `nan`, `v2 doctor`'s exit code, a CI-safe `v2 check` loop, `mkdir -p`, Node.js's tar.xz from a terminal, async generators in `for` (V2's hint already said how; DOCS didn't), SIGKILL of v2 leaving what its children started. Not changed: error positions for a failure inside a file a block loads still point at the block (a nit); a closed stdout stays as `/dev/null`. Windows: 265 unit, 394 `.v2`, 101 CLI tests, and install.ps1's path tests; Linux: 263, 398, 118 (the `.v2` tests on Node 22.13; installer tests); macOS: 262, 398, 110, and installer tests; clippy clean on all three |
| 2026-11-16 | Pre-publish, newcomer round 17 (the rounds continued), run as workflows: two new agents (another fresh Ubuntu 24.04 distro, root only, as a security-minded reviewer feeding hostile input: huge and deep JSON, malformed UTF-8, a 100 MB line, file names with control characters, links out of the project, planted v2.toml, package.json and modules in parent folders, odd PATH entries and language variables; a Windows sandbox named `r17 Lab Ω (Δt=0.5)`, as a researcher automating experiments: numbers across the three languages, dates, seeds, CSV/JSON results, numpy and scipy, Ctrl+C mid-run), then refuters that reproduced each of the 27 findings with the error's hint printed and checked the docs (19 confirmed, 6 partly, 2 by design). One major: an imported .v2 file that is a FIFO hung `v2 check` and runs, and one linked to /dev/zero ate memory, though DOCS calls `v2 check` safe for code you don't trust (now an ImportError, as for the main file). The other reported major, a v2.toml in a shared parent folder trusted silently, is the documented trust model (INTERNALS 18.1, 20.1): DOCS 16 now says which nearby files a run trusts. No crash or internal error. Fixed with tests, by four implementers in their own worktrees, each reviewed, then the reviews' issues fixed and reviewed again: an import of a link loop or a dangling link or of /dev/stdin from a pipe said 'cannot find module'; control characters in file names reached the terminal raw (every path V2 prints of its own files is escaped now, the v2.toml, venv and program paths in messages and v2 doctor too); `~root/x` made a folder named `~root` (a `~name` is refused on Linux and macOS when that user exists, as bash expands it; Word's `~WRL0001.tmp` is a name); exec's output and read_file had no limit (1 GiB, then an IOError); an uncaught error was glued to an unfinished output line; a block arg Python reads under another name (NFKC: the `ﬁ` ligature, the micro sign) wasn't reachable, and reserved names got no next step; V2 functions called from a Python thread, to_v2 of a container of dates or a date-indexed pandas Series, `**opts` and dict merges in Python's and JavaScript's spellings, `@export` renames and `$x` imports, `int()` of a big int, a BOM before JSON (now skipped), NaN in json_stringify, `${x:.3e}` and other formats, a file Excel holds open, install.sh's and install.ps1's paste-in PATH commands for folder names with `$` or a backtick; an ES module a block requires was placed at the block's first line. Docs: what a run trusts, v2.toml links, JSON nesting and list_dir limits, the doctor link for Node.js, `**opts` and dict merges in the Python/JavaScript table, round's range, a @js action block's cost in a loop, names before their let. Left: a pandas Series with duplicate dates still names a block that fails; `a$b` quotes only its tail. Windows: 272 unit, 418 `.v2`, 107 CLI tests, and install.ps1's 13 path cases; Linux: 270, 422, 127 (the `.v2` tests on Node 22.13; installer tests as a user and, the noexec ones, as root in a throwaway distro); macOS: 269, 422, 119, and installer tests; clippy clean on all three |
| 2026-11-16 | Pre-publish, newcomer round 18, run as workflows: two new agents (another fresh Ubuntu 24.04 distro, root only, as the maintainer of a Python and TypeScript codebase bringing V2 in: a src/ package with subpackages and an editable install, npm workspaces, tsconfig paths, ESM and CommonJS side by side, .v2 files in several folders and projects; a Windows sandbox named `r18 git & bash — Čeština`, as a developer who lives in Git Bash and cmd.exe: MSYS paths, CRLF scripts, exec of .sh and .bat files and of Git Bash's tools, Ctrl+C and pipes in each shell), then refuters that reproduced each of the 22 findings with the error's hint printed and checked the docs (15 confirmed, 6 partly, 1 by design: a misspelled module gets no did-you-mean against installed ones). One major: exec's arguments were re-read by Git Bash's own programs (find, grep, printf, sh), which globbed `*.v2`, expanded `{a,b}` and `~`, read `@file` and ate quotes (each argument now goes on the command line so both the C runtime and MSYS read it back as given; batch files and cmd.exe keep their quoting). No crash or internal error. Fixed with tests, by three implementers in their own worktrees, each reviewed, then the reviews' issues fixed and reviewed again, then the second reviews' issues: a .v2 module of another project was told to make a v2.toml it had (one project serves the run, now said in the README and DOCS 7 and 14, and in the hint); a NAME.py in a folder above, a linked helpers.py, `py."../x/core.py"`, a folder below named `2024`, `@import` from a V2 module's alias, at V2 level and in a block; doctor said `ready` for a Python a broken PYTHONHOME or a NODE_OPTIONS stops (it starts the program when one is set); a dual package's names only in its import build, .jsx and .tsx files, a second copy of a package in another folder, Yarn Plug'n'Play, tsconfig paths, TypeScript that is code (enum, namespace, parameter properties, `import =`, `export =`, `<T>x`, Node 24's `module` keyword), an interface imported as a value; on Windows the .sh hint named a `bash` on PATH (WSL's, not Git Bash), `/c/Users/…` paths got a bare 'there is no folder', names Windows refuses (devices, a trailing dot) the raw OS text, and V2_ENGINE_PY=python3 that is the Store placeholder said to install Python. Docs: Git Bash keeps only an exit code's low 8 bits, which backslashes MSYS still halves, the install line for cmd.exe and Git Bash. Windows: 282 unit, 425 `.v2`, 116 CLI tests, and install.ps1's 14 path cases; Linux: 280, 429, 134 (the `.v2` tests on Node 22.13; installer tests as a user and, the noexec ones, as root in a throwaway distro); macOS: 279, 429, 126, and installer tests; clippy clean on all three |
| 2026-11-17 | Pre-publish, newcomer round 19, run as workflows: two new agents (another fresh Ubuntu 24.04 distro, root only, as a developer whose Python and Node.js come from version managers: uv's Pythons and venvs, pyenv and its shims, Miniforge with an activated environment, nvm, asdf and fnm, per-folder versions, versions switched and removed between runs; a Windows sandbox named `r19 Maître ~ files#1 (copy)`, as a power user in the file system's corners: junctions and symlinks, hard links, read-only, hidden and system files, 8.3 names, names that differ in case or end in a dot or a space, long paths, files another program holds open, a folder V2 may not read, PowerShell 5.1's encodings), then refuters that reproduced each of the 32 findings with the error's hint printed and checked the docs (25 confirmed, 5 partly, 2 already handled). Two majors: on Windows `remove_file("data.txt.")` deleted data.txt and `read_file("CON")` waited forever, as Windows drops a trailing dot or space and makes device names devices (every file builtin now refuses those names before the OS sees them, with the `\\?\` form for one that is really there); a venv whose python now runs another Python than it was made with (after an upgrade) was `ok` while every import of its packages failed (now `broken`, with how to make it again, uv's way for uv's venvs). No crash or internal error. Fixed with tests, by four implementers in their own worktrees, each reviewed, then the reviews' issues fixed and reviewed again, then the second reviews' issues, reviewed once more: install lines that can't work (uv's venvs have no pip, `pyenv exec python`, `uv run python`, a venv without pip whose Python has no ensurepip, an activated venv V2 uses), an activated venv whose python is gone or doesn't run, a venv launcher's stale probe, a conda environment or a Python installation named as the venv on Linux and macOS, a damaged venv, FROM for a broken venv; `conda run` without --no-capture-output (a doctor note too; js on Unix: its two pipes), a `~` entry on PATH, doctor's start check for a stale PYTHONPATH and under `ulimit -v`, a block's require() of an own file, a tsconfig alias or a misspelled package, a package named like chart.js; drives that aren't there or can't be reached, /tmp on Windows, read-only files, UTF-16 and UTF-32 files, $HOME on Windows; links that lead nowhere or in a loop (imports, `v2 check`, the CLI and the file builtins, with what fixes them), a module V2 may not read, a file another program holds open, Git Bash paths and `*` in cmd and PowerShell, TOML escapes in v2.toml paths, doctor's folder through a link, one file reached by two paths (by its identity, which a reused inode can't fool), import case on Windows and macOS, a ';' in install.ps1's folder and a ':' in install.sh's. Docs: uv in the README, version managers' shims, `func(x) => x * 2`, the folders every user can write to on Windows. Left: Python's UTF-16 hint can't tell UTF-32 LE apart; doctor keeps a `conda run` py row `ok`, with the note. Windows: 309 unit, 428 `.v2`, 138 CLI tests, and install.ps1's 15 path cases; Linux: 309, 432, 152 (the `.v2` tests on Node 22.13; installer tests as a user and, the noexec ones, as root in a throwaway distro); macOS: 308, 432, 143, and installer tests; clippy clean on all three. CI then found that newer Rust's create_dir_all quietly succeeds at a drive that isn't there (`make_dir("Z:/")` now checks the folder is there), and two tests that pinned Rust's and Python's own wording |
| 2026-11-17 | Pre-publish, newcomer round 20, run as workflows: two new agents (another fresh Ubuntu 24.04 distro, root only, as a developer who lives in a language other than English: Turkish, German and Japanese locales, UTF-8 and legacy, set and mixed, the Turkish i, decimal commas, Intl and Python's locale module in blocks, localized messages from exec, Japanese and emoji in source, names, file names, arguments and input(); a Windows sandbox named `r20 {Ñ} C++ ⚙ runner`, as a developer who runs V2 from other programs: Python's subprocess, Node's child_process, PowerShell and cmd, no console, closed stdin, redirected output, the caller killing v2 mid-run, many runs at once), then refuters that reproduced each of the 25 findings with the error's hint printed and checked the docs (17 confirmed, 8 partly). One major: runs started at the same moment deleted each other's private temp folder, so 2 to 5% of 8 runs at once failed with EngineCrashed (a folder now counts as a reused PID's only when its process started seconds after it, and a folder changed in the last seconds is never removed). No crash or internal error. Fixed with tests, by four implementers in their own worktrees, each reviewed, then three more passes on the reviews' issues, each reviewed, then the last reviews' issues: hints for numbers written in other locales (points, spaces, NBSP, NNBSP and apostrophes between thousands, U+2212, Arabic and other digits with their marks; each hint followed in Python), the iconv line's code page from the locale and the file's own path, euc-jp, UTF-16 only with its byte-order mark, decode() and encode() given an encoding, the decimal comma wherever it stops parsing and thousands commas (`1,000,000`, `1,234,567.89`), full-width characters and U+3000 from an input method (in directives too), bidi characters escaped in printed names, v2.toml bare keys with `ı` or `ö`, a Mac's decomposed file and folder names (the CLI, imports, the file builtins), did-you-mean across diacritics and case (a missing import on Linux too), @export of a full-width name, exec's argv[0] as written, `v2 CHECK`, pip's package names (`yaml` → PyYAML), `~` in V2_ENGINE_*, no TEMP in a caller's environment (doctor too), exit() taking Windows' unsigned exit codes, NODE_OPTIONS in a js crash, input()'s hint for a program feeding v2, the installer's checks under a German, Turkish or Japanese locale, single quotes for pasted paths with `$` or a backtick. Docs: v2's standard streams are UTF-8 on every OS, a language's own case and number formats through a block, list_dir's order, /tmp where `C:\tmp` exists. The Mac's Node writes de-CH with an ASCII apostrophe, newer ICU data than CI's U+2019: the test takes either. Windows: 322 unit, 440 `.v2`, 146 CLI tests, and install.ps1's 15 path cases; Linux: 322, 442, 164 (the `.v2` tests on Node 22.13; installer tests as a user and, the noexec ones, as root in a throwaway distro, under a German locale too); macOS: 321, 442, 155, and installer tests; clippy clean on all three |
| 2026-11-17 | Pre-publish, newcomer round 21 (run with agents, as workflows were off for the session): two new agents (another fresh Ubuntu 24.04 distro, root only, as a developer installing Python and Node.js packages every way a modern Linux offers: pip into the system Python and PEP 668, --user and --break-system-packages, apt's python3-* packages, pipx, uv, conda, editable installs, namespace packages, compiled extensions, npm -g, npm link, pnpm and Yarn Plug'n'Play; a Windows sandbox named `r21 wsl-bridge (Ľudo's)`, as a developer whose code lives in WSL, running the Windows v2 on `\\wsl.localhost\…` with a throwaway distro of its own), then refuters that reproduced each of the 23 findings with the error's hint printed and checked the docs (15 confirmed, 6 partly, 2 already handled). Four majors, all on Windows: write_file on a `\\server\share\…` path took `log 10:30.txt` as a file `log 10` with a hidden stream (the `:` check now runs after a share as after a drive); from a WSL folder, exec of cmd or a .bat ran in C:\Windows and reported success (now refused, unless the line first moves to an absolute folder with pushd); a venv made in WSL was told `py -m venv --clear`, which half-deleted it (a venv the other system made is now kept, and a venv beside it for this system named in V2_ENGINE_PY); every Linux symlink seen through `\\wsl.localhost` was called broken, with advice to delete it (now named a Linux (WSL) symlink, which Windows can't follow). No crash or internal error. Fixed with tests, by four implementers in their own worktrees, each reviewed and the reviews' issues fixed, then a second review of the merged whole and its issues: WSL's names with `:` or `?` (its private-use stand-ins) reached by imports and FILE, shown escaped; a name ending in a dot or a space in imports and FILE; a script run by its `\\?\` path, whose `/` the file builtins and exec now read; `/mnt/c/…` as Git Bash's `/c/…`, other Linux paths and programs named, make_dir of `/root/…` refused; one module through `\\wsl$` and `\\wsl.localhost`; a WSL distribution that isn't there; WSL's pipes and devices refused unread (they hung 10 s, and a /dev/zero node read without end); a Linux interpreter configured on Windows; a .bat engine, or a .bat found on PATH, in a share folder; doctor broken for `conda run` without --no-capture-output; a pip name used as the module's (`pyyaml` → `yaml`, namespace packages and editable installs too); a third loop name, `*args`, `catch (e: Type)`; whole lines from threads of a forked worker; a missing system library; the fileno message; an ArityError from a callback; an activated conda environment's install line. Docs: code in WSL (which v2 to use), apt's python3-<name> packages, pip names, os.walk's block form, devices on a share. Windows: 339 unit, 443 `.v2`, 162 CLI tests (the WSL-share tests with V2_TEST_WSL_DISTRO set); Linux: 334, 447, 165 (the `.v2` tests on Node 22.13; installer tests as a user); macOS: 333, 447, 156, and installer tests; clippy clean on all three |
| 2026-11-17 | Pre-publish, newcomer round 22 (run with agents): two new agents (another fresh Ubuntu 24.04 distro, root only, as a developer whose scripts draw on the terminal: progress bars and spinners from blocks, colors with and without NO_COLOR, FORCE_COLOR and TERM=dumb, isatty checks, the terminal's width, input() and getpass, curses, Ctrl+C in the middle of a bar, on a pseudo-terminal and piped; a Windows sandbox named `r22 portable =py+node= [x64]`, as a developer using portable runtimes: python.org's embeddable zip, a second Python, Node.js's zip, a venv made from a portable Python, runtimes moved or deleted), then refuters that reproduced each of the 16 findings with the error's hint printed and checked the docs (all 16 real, 4 smaller than reported). Six majors: blocks decided whether they had a terminal from the worker's own descriptors (V2's stderr), so chalk wrote escape codes into `v2 x.v2 > out.txt`, rich, ora and cli-progress drew nothing live on a real terminal, and the docs said neither (decided on 2026-11-17: blocks see V2's terminal: `init` tells each worker which of V2's stdout and stderr are terminals and their size, and Python's isatty and terminal sizes and Node's isTTY, columns, rows and tty.WriteStream's methods answer for them; on Windows v2 turns on VT processing for its consoles and puts their modes back at every exit); a script couldn't ask for a password, as getpass fails in blocks and its message pointed to an input() that echoes (decided on 2026-11-17: `input(prompt, echo: false)`, echo off on a terminal until the line ends, back on Ctrl+C and while Ctrl+Z has v2 stopped); the README's line for a job that outlives V2 held exec until the job ended (now `setsid -w sh -c "job … &"`, which also keeps the job under load); a venv whose portable base Python was moved had its cause cut mid-path and a fix that used `py`, another Python (the missing Python is named from pyvenv.cfg's home, and every remake line uses the venv's own base, py only when PATH has it). No crash or internal error. Fixed with tests, by three implementers in their own worktrees, each reviewed and the reviews' issues fixed: Ctrl+C gives the terminal back (the settings saved at startup, the cursor shown) when v2's stdout is a terminal or v2 itself changed it, so a pager keeps its mode; the cursor also comes back after exit(n), an uncaught error and a closed pipe; a closed stderr ends the run with 141 as stdout's does; colorama on Windows passes a block's escape codes through; shutil is changed at its first import, not at startup (the first @py block 2 ms faster on Linux, 8 on Windows); the fileno message gives subprocess's advice only to subprocess and os, and tells curses that a block has no terminal; python.org's embeddable package (no pip, no venv, its ._pth decides sys.path) is named in hints and doctor, with virtualenv where it has it; a missing standard module (tkinter, a module only another system's Python has) gets "pip can't add it"; PYTHONPATH, PYTHONHOME and NODE_OPTIONS shown whole; V2_ENGINE_PY over a project's venv gets a doctor note and an ImportError hint; npm.cmd as V2_ENGINE_JS is named npm. Docs: blocks and the terminal, the order of a block's low-level output, the embeddable zip, input's echo. The terminal tests read what v2 draws until it has ended, and the terminal's settings through the master, as on macOS the exit of a session leader waits until its output is read and revokes the slave. Windows: 351 unit, 448 `.v2`, 169 CLI tests (the WSL-share tests with V2_TEST_WSL_DISTRO set); Linux: 346, 453, 177 (the `.v2` tests on Node 22.13; installer tests as a user, and as root with the noexec mounts); macOS: 345, 453, 167, and installer tests; clippy clean on all three |
| 2026-11-19 | Pre-publish, newcomer round 23 (run with agents): two new agents (another fresh Ubuntu 24.04 distro, root only, as a developer doing heavy and parallel work across languages: multiprocessing pools with fork, spawn and forkserver, concurrent.futures, Python threads and Node worker_threads and child_process.fork calling back, async on both sides, 100 MB values, 100,000 calls, a run of minutes, call timeouts; a Windows sandbox named `r23 busy files ‹Łódź›`, as a developer automating file chores on a busy machine: files other programs hold open, lock in part or map, attributes, a 2.5 GB file, 100,000 files, junctions, long names, Windows' own tools through exec), then refuters that reproduced all 27 findings. Two majors: write_file over another program's byte-range lock emptied the file, then said it couldn't write; exit(n) inside a call from Python lost Python's buffered file data, though the README said open files are flushed. Fixed with tests: write_file on Windows opens a file without cutting it and holds a lock of the whole of it through the cut and the write (another program's lock, or a mapping, refuses it with the file whole; a review showed a lock only looked for let a program that locks on and off cut it); a pipe or a mailslot is written once; read_file and input() tell UTF-8 cut at its end (a log still being written) from a code page; remove_file removes a junction or a link to a folder, not what it points to (a dead or read-only one too), and refuses `f.txt/` on every OS (Windows deleted f.txt); names over 255 UTF-16 units, a mapped file, a running .exe, a held v2.toml and the 1 GiB limit get hints, and the busy-file hint fits the verb; exec reads Windows tools' output a line at a time in a single-byte code page (attrib's ANSI names at a UTF-8 console; a UTF-8 line next to them stays) and whole in a double-byte one; a command line over 32,766 characters and a program at a long path (started by its folder's 8.3 path when it has one, a batch file from 247) are said as such; a class or a function imported as a module is named so (Python, and Node's built-ins); Python's open files are flushed after exit(n) inside a call (JavaScript's pending stream writes are lost there, as with process.exit(): the README says so); a JavaScript block's stdin listener fails at once; a table far over 64 MiB is refused before converting it; the forked-process, nested event loop and route messages; a low ulimit -v is no longer called a missing library (and is named only when below what the engine needs; doctor and a run agree); a fence's closing line with more after it is pointed at; a note when a worker still running 1 s after the end is stopped; a waited import's error shows the line that used it. Docs: renaming over an open file on Windows, sizes and times, call_timeout, async calls across languages, pool callbacks, raw fd writes, fenced blocks in expressions. Four implementers in their own worktrees, each reviewed (files and exec twice); the round's agents were stopped on 2026-11-18, and the last review fixes, the merge (one cut_utf8 for read_file and exec) and the checks were done without agents; the workers' change had no review. Windows: 356 unit, 460 `.v2`, 185 CLI tests (the WSL-share tests with V2_TEST_WSL_DISTRO set); Linux: 350, 466, 184 (the `.v2` tests on Node 22.13; installer tests); macOS: 349, 466, 173, and installer tests; clippy clean on all three |
| 2026-11-19 | 1.15, the interpreter's speed (before the compiler phase): frames reused, loop iterations sharing one frame when nothing can keep it, arguments bound without the binder when nothing can go wrong, ints read in place, guard clauses and tail returns, cached method lookups, no formatting on the usual paths. Instructions against the baseline: while -60%, for -55%, calls -50%, lists -45%, fib -42%, strings -41%, errors -40%, dicts -38%, closures -33%; wall time 1.4-3.6x faster on Linux and Windows (numbers in 1.15). Two regressions of its own were caught by wall time, not instruction counts: a copy of a string held through `s +=` made each append copy it (append_cost.v2 now times each kind of target), and copies of every loop variable (needed only for items whose release can be seen, now made only for those) cost a `for` over a range 25%. One review agent wrote programs from 5.1 and 5.6 and found four changes in the order of releases or the collector's pacing, all fixed with tests (1.15). tests/host/functions/fast_paths.v2, its output from the rules (the baseline binary gives it too); the baseline and new binaries agree on every test file and on 13,500 generated programs. Windows: 356 unit, 464 `.v2`, 185 CLI tests; Linux: 350, 470, 184; macOS: 349, 470, 173; clippy clean |
| 2026-11-19 | `v0.1.0-alpha.2` published: `v2-reboot` fast-forwarded into `main` (151 commits), the tag `v0.1.0-alpha.2` at a096a49 (its release run rebuilt the binaries from the tag), and the draft published as a pre-release with the binaries for Windows, Linux (glibc 2.35+) and macOS (Apple Silicon). CI green on the tag, `main` and `v2-reboot`. The README's one-liners run against it, Windows into a scratch folder without changing the PATH and Linux and macOS with a throwaway HOME: each installed 0.1.0-alpha.2 from the release and ran a program and a Python block |
| 2026-11-25 | Moved to a new Linux machine (CachyOS). The history was cleaned up: every commit is SirOxygenFish's, commit trailers and a notes file that didn't belong were dropped, and `v2-reboot` was folded into `main`, now the only branch. The tags were recreated on the rewritten commits |
| 2026-11-26 | Phase 3, ahead of Phase 2: pull request #2 by IgorCielniak built custom engines (`v2.toml` tables, `define_engine`, `run` and `bridged` kinds), the nine built-in run engines, the fake adapter and their tests. On top of it: a custom run engine got its command twice (`perl -w FILE extra -w FILE extra`); the conformance kit `examples/vep_check.rs` (49 checks from a file of snippets; the py adapter passes them all, which keeps the kit to the spec); `examples/lua_adapter.lua`, written by an agent that read only DOCS and INTERNALS, passing the kit on Lua 5.4 and 5.5, whose twelve questions became spec text (9.1, 9.3, 9.4, 9.6, 9.9, 10.3-10.5, 17.5); VEP/1 frozen and the minimal adapter profile (17.6). A review found eight bugs, each fixed with a test: a run engine's definition block at a file's top waited forever and failed a later block; `define_engine` took Phase 2's tags; its `V2_ENGINE_<TAG>` wasn't trimmed or unquoted; a variable hid where a `v2.toml` engine was declared; a closed stdout or stderr gave EngineExitError or nothing, not 141; missing custom programs lacked 18.1's hints and doctor's `-` columns; a string command's suggestion; a program file that can't run counted as available; past 1 GiB of a block's value said the block failed. CI installs Lua and requires the run engines each runner has. Windows' run-engine lookups wait for CI. Linux: 353 unit, 190 CLI tests and the `.v2` files pass but packages.v2 (Node 24's double line, also before) |
| 2026-11-26 | Shells out of the built-in run engines: `bash`/`sh`, `pwsh`/`powershell` and `cmd` were wrappers over what `exec` and V2 itself do, the parts that don't travel between systems (cmd Windows only, bash on Windows only through Git Bash, PowerShell rare elsewhere) and most of Phase 3's Windows special cases. A shell is one `define_engine` line, which DOCS 5 shows and their tags' EngineUnknown says. R58 is now the lua engine, the shell tags' message and doctor's rows. |
| 2026-11-26 | Interpreter speed measured again on the new machine (release, Python 3.14): `fib(32)` 510-600 ms against Python's 168, the calls benchmark 240 against 149, a 10M loop 245 against 500. The instruction counts are close to Python's; V2 runs them slower because every value, reference count and borrow flag goes through memory. A prototype compiling function and loop bodies into closures was correct but gained only 9-16% on calls and lost 5-8% elsewhere, so it was set aside. The fix is a bytecode VM (Later); parked until I say go |
| 2026-11-26 | Phase 3 landed on `main`: CI green on Windows, Linux and the minimum versions (the Windows job caught one test that compared the `v2.toml` path whole, and Windows shows its long form; it now compares the end). `main` fast-forwarded with IgorCielniak's commit kept, so pull request #2 shows merged; the work branches deleted. **Phase 3 complete.** No release yet |
| 2026-12-01 | `llms.txt`: the language in about 350 lines for coding agents, written from DOCS (which wins where they differ): running, the host language, builtins, blocks, `@export`/`@import`, values and handles, errors, run and custom engines, `v2.toml`, and a table of Python and JavaScript habits with V2's form. Its seven examples run as tests beside DOCS's and README's (`llms-N`), outputs written from the docs. README links it. Phase 2 starts next |
| 2026-12-01 | 2.2, `extern`: libraries found as 16.2 says (the `.v2` file's folder first, where a library that doesn't load is the error; then the system's search; Linux's highest-versioned `libN.so.X`; on Windows never the current folder), every symbol looked up before anything binds, calls through libffi with range-checked arguments, `const char*` both ways and native pointers as handles no worker owns, and C's buffered output kept in order with V2's. Tests from INTERNALS 16 and DOCS 12: `tests/ffi` (R23, R24's extern cases, values, marshal errors, pointers, binding, output order through a pipe, missing symbols, handles across engines) and run.rs (R25's search order per OS, a broken library next to the script, a DLL only in the cwd on Windows, libraries built next to the script). Found while building: a signal that cut a C `sleep` short let the next statement run (now stopped as after a worker's reply), and two native functions of the same symbol compared unequal, against 5.2. Unspecified messages written into INTERNALS 16.5-16.6. `llms.txt` has an `extern` section |
| 2026-12-01 | 2.2's review (two finders, a refuter each; 7 of 8 findings confirmed), each fixed with a test that fails without the fix: an interrupt lost what C's stdio still buffered; a failed flush of C's stdout went unnoticed (a closed pipe let the script run on, or a loop printing only from C run forever; a full disk lost the output silently), now stdout's error as a print's is, with a flush every 256 native calls; one library named two ways gave unequal functions (now by address, 5.2); a str for a `CHAR*` or `LPSTR` parameter missed 16.5's message; hints for native pointers suggested blocks and `to_v2`; INTERNALS printed extern functions two ways (`<func cos (extern)>` now, 5.10). Also fixed: a path spec that isn't on disk but loads (macOS's dyld cache) was refused. Rejected: a symbol found through the library's dependencies binds, as dlsym and ctypes do |
| 2026-12-01 | 2.1: run engines and compiled programs share `Interp::run_program` (spawn, stdout streamed or captured, the stderr tail, `call_timeout`, tree kill, EngineExitError), with unit tests. 2.3, C blocks on Linux (my rule: Windows and macOS after the phase, in 2.7's platform step): the `c` engine (cc, gcc, clang; doctor's row; 7.8's install lines), 15.3's scan of definition heads over the cdecl tokenizer, 15.2's export table with what `*` left out and why, `unit.c` with `v2.h` and the shims, the build cache (key, local headers, temp folder and rename, sweeping, the run dir without a usable `~/.v2`), gcc/clang diagnostics mapped to `.v2` lines in a BuildError, loading with evict-and-rebuild, program mode, definition blocks that wait for their first call, `flags` paths from the `v2.toml`, `v2 cache clean`. Found while testing: a damaged library's rebuild took a new ordinal and so a new entry; fixed with R20. Tests: `tests/compiled/c` (R06, the 11.2 types, `*`, programs, errors, waiting, ordinals), run.rs R20, R56, `cache clean`; tests that listed the known engines no longer depend on the OS. CI requires `c` on the Linux jobs. This machine's `~/.v2` is read-only (`dr-x------`, made 2026-11-26), so runs here build in the run dir and cache nothing, as 15.6 says |
| 2026-12-01 | 2.3's review (two finders, a refuter each; 7 of 11 findings confirmed, 6 distinct), each fixed with a test that fails without the fix: a cached library cut short was never rebuilt (`cannot read file data`, or SIGBUS with no message), now checked against its ELF headers before `dlopen`; an entry left with `build.log` but no library broke the block for good; a library missing V2's symbols was rebuilt but the stale image dlopen keeps for its path was bound again (now loaded from a copy); a comma in the script's folder broke the rpath (`-Xlinker`); a linker's `undefined reference` line was dropped from the diagnostics; BuildError columns counted bytes. Rejected: a wrapped program's `#include` lines leave their `#ifdef` (15.5 says so), a program linked against a library beside the script has no rpath, unsupported types in heads read as unreadable (16.3), a stored build error keeps its first trace (5.9) |
| 2026-12-01 | 2.5, Rust blocks on Linux: the `rust` engine (`rustc -vV`, the host-triple check, 1.56+; the rustup sysroot pin on a cache miss), 15.3's tokenizer and item walk (nested comments, raw strings, lifetimes, attributes skipped; generics, `unsafe`, `async` and `where` unreadable; types as token lists), `lib.rs` with `mod v2`, `catch_unwind` shims and a panic hook that records the panic's body line, `String` and `&str` both ways, programs that may define helpers without `main`, rustc's JSON diagnostics mapped to `.v2` lines. A panic is a ForeignError with `lang` `rust`, `foreign_type` `panic` and the frame `f (main.v2:L, in @rust fast)`; the library keeps working. Found while building: Rust's `usize` isn't `u64`, so shims keep integer types as written. Tests from DOCS 11 and INTERNALS 15: `tests/compiled/rust` (R21, R51, R57, types, programs), R51's and R57's C parts, the toolchain's judging; DOCS 1's taste example and 11.4's now run as tests (the first had a stale skip reason). CI requires `rust` on the Linux jobs |
| 2026-12-01 | 2.5's review (two finders, a refuter each; 13 of 15 findings confirmed, 11 distinct), each fixed with a test that fails without the fix: rustup's proxy was probe-cached, so a folder's `rust-toolchain.toml` picking a toolchain for another target or too old went unchecked (now never cached; a build's pinned rustc is judged and cached by its own path); a configured `rustup run stable rustc`, `rustc +stable` or `env rustc` broke every build (the pin compiles with the toolchain's rustc alone); a `&'static str` parameter let the function keep a string V2 frees after the call (now refused, so R57 and 15.3 say `&'_ str`); a Rust export's `println!` into a closed pipe was a catchable ForeignError, not 141, and a C export's `printf` there went unnoticed; a rustc error with no place in the body made the message rustc's raw JSON, and a linker's reason was lost; shim locals clashed with exports named `v2_a1` and statics named `v`; a panic caught inside an export left its line for the next; a payload whose `Drop` panics aborted V2; `cr"…"` and `r#type` misread; `*` exports' wrapper errors said "generated code"; doctor's fix line for a broken rustc named Node.js. Rejected: two findings the spec covers as written |
| 2026-12-01 | 2.6 on Linux: an `@import` inside a `@c` or `@rust` definition block gets a route (13.6) and a generated function by its local name (C `const char* mean(const char* args_json)` in `v2.h`, Rust `fn mean(args_json: &str) -> Result<String, String>`); `host_call` checks it runs on the calling thread during that call, decodes the JSON array, calls the route at the native call's place as one level of the depth limit, and returns JSON text (valid until the next call) or NULL with `v2_last_error()` as `Type: message`; `exit(n)` inside it ends the run past every native frame without a `finally`; a panic inside V2 resumes once the native call returns. Tests from DOCS 8.3/11.6 and INTERNALS 15.9: R50 (DOCS 8.3's Rust calling `py.statistics`, a Python error reaching C, `exit(4)` from C), V2 functions from C and Rust, another thread refused; DOCS 8.3 runs as a test |
| 2026-12-01 | 2.6 review (two finders, a refuter each; 8 confirmed, fixed with regression tests that fail on the pre-fix binary): a cyclic list or dict returned to compiled code overflowed V2's stack (now 10.5's MarshalError; nesting held to 256 both ways); output out of order, or Rust's lost, around a reverse call when stdout isn't a terminal (V2's pending output written and the library due again before returning to native code); a Rust panic after a nested call into the same library lost its line and printed Rust's own message (the in-shim flag is restored, not cleared); a reverse call from a thread-exit destructor or a C atexit handler aborted V2 (thread-locals read with `try_with`); `args_json` followed `json_parse`'s rules (a 64-bit overflow is a Float on the compiled path), and bytes that aren't UTF-8 were replaced instead of being a MarshalError; a compile error in a Rust per-import function was reported at the block, not its `@import` item; a module selector on a compiled engine (`c.bar`, `rust.bar`) was an internal error (13.5's ImportError now). After an internal error inside a reverse call, later calls into V2 are refused |
| 2026-12-01 | 2.4, C++ blocks on Linux: the `cpp` engine (alias `cxx`; `c++`, `g++`, `clang++`, as `c`'s minimums), `unit.cpp` with `-std=gnu++17` and no `-lm`, the C++ dialect of 15.3's scan (raw strings `R"d(…)d"`, `[[…]]`, `noexcept`; members defined outside their class, `int S::f() {`, aren't top-level functions, which INTERNALS 15.3 now says), digit separators for C and C++ (3.8), shims inside `try` that turn a `std::exception` into a ForeignError (`lang` `cpp`, `foreign_type` its type name, mangled on gcc) and anything else into `unknown`, `std::string` parameters and results (a NUL byte is a MarshalError), `std::cout` in program order, programs, and calls into other languages (2.6) from C++. Also: `v2 app.c` (`.cpp`, `.rs`) on Linux says to put the code in a `@c` (`@cpp`, `@rust`) block, as for Python, instead of "not in this version". Tests from DOCS 11 and INTERNALS 15: `tests/compiled/cpp` (R22, R51, R57, the library, errors, programs, calls), the scan's unit tests (swap-out proofs for raw strings and digit separators); DOCS 11.1 runs as a test. CI requires `cpp` on the Linux jobs |
| 2026-12-01 | 2.4 review (two finders, a refuter each; 7 confirmed, 6 distinct, fixed with tests that fail on the pre-fix binary): a wrapped program moved `#include` lines out of raw strings, comments and initializers (now read from tokens; the comment case was C's since 2.3); `[[attr(args)]]` before a function made the attribute its name; C++ keywords (`decltype`, `alignof`) made a program statement a function; an unsynced `std::cout` came out at exit; the unused `static` helper broke `-Wall -Werror`; an `#ifdef` pair of `const char*` and `std::string` definitions built a shim for the wrong one (shims now let C++ convert, results go through an overloaded helper). Also from a refuter's corrected program: what a library's constructor prints as it loads now comes out where it loaded. Kept as specified: an `#include` under `#if` in a wrapped program moves out of its conditional (15.5 now says so; write `main` for that) |
| 2026-12-01 | 2.7, the Linux sweep so far: R17's native part (`cross/order/order_native.v2`); ch. 21's compiled and native rows that had no test: no compiler on a cache miss, a constant in `@export`, an inner `@import` called before its target loads (compiled), native code calling `exit()` (workers stop), a program past `call_timeout` (tree killed), a cached library missing a dependency (FFILoadError at once, the entry kept) |
| 2026-12-03 | I said: no Windows or macOS for now; finish Phase 2 on Linux, working properly and fast. Native calls made faster (5M calls of a two-`long` C export: 141 ns a loop pass, now 113; a V2 function: 91; `extern`: 117, now 111): compiled exports now have one shim signature, `void __v2x_f(const v2_slot*, v2_slot*, char**)`, called through a function pointer instead of libffi (15.4, `v2abi` 2), a fast path evaluates a native call's arguments into a stack array and follows a settled `@import` (it used to settle on every call), and the per-call locks (`Out`'s pending check, `NATIVE_DIRTY`) became flags and atomics. `bench/c_calls.v2` and `bench/extern_calls.v2` measure it. Errors read better: C++ exception types demangled (`std::out_of_range`, not `St12out_of_range`), an exception or a panic with no line of its own reported at the function's definition instead of the block's first line, and an uncaught BuildError no longer prints its first error twice. Measured: a cached block loads in 1-2 ms; cold builds of a one-function block take 41 ms (C), 140 ms (C++), 123 ms (Rust) |
| 2026-12-03 | Review of the native call work (two finders, a refuter each; 3 confirmed, fixed with tests that fail on the pre-fix binary): libraries' buffered output was flushed in load order, not call order (a regression of the per-library flags; now a call into another library than the last one first flushes what is due, which also fixed an older case: C's buffered `printf` coming out after a later Rust `print!`); `<cxxabi.h>`, included for demangling, declared `namespace abi` and broke a block using that name (now `__cxa_demangle` is declared alone); and, older, a loop printing through an unsynced `std::cout` never noticed a closed pipe (`__v2_flush` now returns non-zero when the library's own stdout failed, so the run stops with 141). Rejected: user macros named like shim locals (15.2 reserves only `v2_`/`V2_`/`__v2`), `-Wuseless-cast -Werror` (not promised), an `#ifdef` pair's error line (the scan's first definition, as specified) |
| 2026-12-03 | I asked for three speeds checked: interpretation, compilation, already compiled (release build, Linux, best of 3-5 runs). **Interpretation**: unchanged since `v0.1.0-alpha.2` (fib(32) 507 ms, 10M loop 242, while 190, calls 234, closures 221, lists 144, dicts 167, strings 155, try/catch 355); against Python 3.14 (161, 492, 698, 146, 81, 81, 81, 287, 245) top-level loops and strings are faster, calls 1.6-3x slower, and a loop inside a function (a prime count) 1.7x slower, where Python's specializing interpreter is fastest; the bytecode VM stays the fix, parked. **Compilation** (cache miss, toolchain probe cached): C 36 ms (gcc alone 23), C++ 177 → 151 ms for a block using `<string>` and 143 → 68 for one that doesn't (V2's helpers included `<string>` and `<iostream>` in every block; now only when a signature uses a string, or the body included `<iostream>`), Rust 120 ms (rustc alone on the body 36: about 50 ms is code generation for `std`'s panic and thread-local machinery V2's support code needs, kept). **Already compiled**: a cached library loads in 1-2 ms, compiled code runs as fast as the same code in a standalone `gcc -O2` binary (449 vs 448 ms), a call costs about 113 ns against 91 for a V2 function; a cached program ran in 7.3 ms, 6 of them two `/proc` scans for the tree kill: now `getsid` per pid, 1.9 ms (and `exec` and run engines gain the same) |
| 2026-12-03 | Phase 4, 4.1 and 4.2 (the spike). INTERNALS 0.1 says "one semantics" and 5.12 describes compiled code; `bench/diff.py` runs programs under two binaries (or one binary with `V2_TEST_NO_VM`, debug builds only) and compares stdout, stderr and the exit code byte for byte; `bench/gen.py` writes random programs from DOCS 3. The spike compiles ints, names, assignments, operators, `if`, `while`, `for` over a range, `return` and positional calls; anything else in a body keeps the whole function on the walker. Calls between compiled functions stay in one dispatch loop (an activation per call, the callee held in its register until the call ends, each counted as 2 KB by the stack guard). Getting fib under the gate took more than dispatch: most of the cycles were store-forwarding stalls (a value built on the stack, then copied with wider loads than it was written with), so values now go straight to their registers. Release build, best of 5: fib(32) 514 → 235 ms (Python 3.14: 160), a prime count in a function 169 → 46 (Python: 99.5), 200 recursions 9,000 deep 247 → 64 ms with peak memory 16.2 → 12.4 MB; the top-level benchmarks (calls, loop, while) are unchanged, as loop regions (4.5) are what reach them. A side effect: under `ulimit -v` 50 MB a release build now ends 9,000-deep recursion with 5.9's RecursionError and its ulimit message (as debug builds did), so `a_virtual_memory_limit_gets_a_smaller_interpreter_stack` passes in release too. Checked: `cargo test` (only `packages.v2`, Node 24), clippy, and `bench/diff.py` with no difference on every test file and 1,300 generated programs both ways (the pre-VM binary, a42fc4e, against this one; the walker against compiled code in one debug binary); `tests/host/functions/vm_calls.v2` added |
| 2026-12-03 | Review of the spike (two finders, a refuter each; 3 confirmed, fixed with tests that fail without the fix): a compiled function called from another compiled function read its call sites from the outer function's table when its callee wasn't a function (a macro's `code` meant the loop's entry code), so `x(1)` on an int crashed (exit 101) or reported another call's error; a failing unary minus released its operand after the enclosing scopes, not before (`@py`'s `__del__` order); and compiling a 6,000-term sum overflowed a 16 MiB stack (`ulimit -v` 200 MB) where the walker runs it, so compiling now stops at the stack guard's line and leaves such a body to the walker. Rejected: in debug builds, mixed walker and compiled recursion meets the stack guard before 10,000 calls (frame sizes, which 5.9 leaves to the build). The finders also ran about 4,000 generated programs of their own with Python handles logging their release: no other difference. New tests: `vm_calls.v2` (more), `engines/py/vm_release_order.v2`, `a_long_expression_runs_under_a_memory_limit` |
| 2026-12-03 | Phase 4.3: compiled functions hold everything a function without closures can: list and dict literals, f-strings, members, indexing, slices, `?.`, method calls, named, default and spread arguments, `for` over lists, dicts, texts, bytes, workers' iterators and `range(…)`, `try`/`catch`/`finally`, and assignments to members, indexes, outer names and constants. Each takes the walker's own step helpers (split out of `chain`, `assign`, `fstring`, `direct_call_named` and `exec_for_in`, behavior unchanged) so messages, hints and release order stay theirs; values in the making wait on side stacks (method targets, dict maps, f-string texts, gathered arguments, iterations); an error in a `try` unwinds to its catch entry and resumes at the handler; `break`, `continue` and `return` leaving a `try` run a copy of its finally compiled on that path; a rare statement (an assignment by name) runs on the walker with the window's scopes lent as frames. `V2_TEST_VM_WHY` (debug) says why a function stays on the walker; `bench/gen.py --py` writes programs whose Python objects log their release. Checked: a unit test compiling every function in `tests/` and `bench/`; `bench/diff.py` on every test file and 11,000 generated programs (3,000 logging release order) with no difference, both ways. Review (two finders, a refuter each; 4 confirmed, fixed with tests that fail without the fix): a catch without a name released the caught error before its scope (the walker's copy outlives it); `for k in d` and `for k in mapping` let go of each entry's value (a worker's pair) before the iteration, not after; and a finally compiled on every path multiplied the code of trys nested in finallys until scope and handler numbers wrapped (a crash, or errors sent to another try): a body past 65,536 ops now stays on the walker. New tests: `vm_values`, `vm_loops`, `vm_try`, `vm_assign`, `vm_nested_try`, more of `engines/py/vm_release_order`, `a_function_with_very_many_trys_counts_right` |
| 2026-12-03 | Phase 4.4, first round. The walker's other call paths (named arguments, defaults, `call_value`'s callbacks) run a compiled body that loops in a window holding the frame's values, moved back before the walker leaves the frame; a short body stays walked (moving its values cost more: calls 237 → 265 ms when every body went). Two more store-forwarding stalls gone: a value returned out of the dispatch loop to the walker, and an int written to an outer frame (a tiny function reading and writing a module variable: 1.42G → 1.09G cycles, the walker's 1.16G). Benchmarks in 4.4's box: function code 2-3.6x faster, top-level loops unchanged (4.5's), lists 1-2% slower; peak memory the same or lower. No difference on every test file and 2,500 generated programs, both ways |
| 2026-12-03 | Phase 4.4 and 4.5. Loop regions: a `while` or `for` the walker reaches (the top level's, or in a function it runs) whose loop needs no heap frame compiles once as a region, its scopes in registers and the frame it is in its outer frame; a `return` in it leaves as the walker's. `op=` on an outer name takes the walker's fast path (an int in place) or does what `compound_slot` does natively (the old value, the right side, the store), where it first ran the statement on the walker with lent scopes: that had made `while` 1.5x slower than the walker. Calls with named arguments keep them in registers and go straight into the parameters on `direct_call_named`'s path (gathering them in vectors had made `calls` 1.2x slower). More store-forwarding stalls gone: an int written over an int in a frame, a value returned to the walker. Every benchmark is now faster than before Phase 4 (numbers in 4.4's box); peak memory the same or lower. Checked: the unit test (every loop compiles as a region too); every test file and 12,000 generated programs (2,800 logging release order) agree both ways. Review of 4.4 and 4.5 (two finders, a refuter each; about 12,700 programs of their own, collector pacing included): no behavior difference; one confirmed finding, INTERNALS 5.12's text on `op=` left stale, fixed. A finder noticed, in the walker alone, that when a collection fires can vary between runs when handles sit in remembered frames (counted once by address); not a Phase 4 matter, noted |
| 2026-12-04 | Phase 5 planned with my answers: the DOCS examples checked by hand, a short README, `#!` lines, `v2 check` finding undeclared names, static members of imported classes, `extern` structs, out-parameters, callbacks, variadic functions and headers, lists, dicts, callbacks and Cargo crates for compiled blocks, narrower closure capture and compiled closures, Lua's adapter built in. Dropped: standard library additions (a block exports what is missing). Later: the other run engines' adapters, more speed. The platform step and v0.1.0 wait for my idea and my go |
| 2026-12-04 | 5.5: `extern` reaches structs, pointers to lists and dicts, typed pointers, callbacks, variadic functions and headers (DOCS 12.1-12.5, §16.8-16.11). The review's 18 confirmed findings are in its box, each fixed with a test; the reviewers' programs fail on the pre-fix binary. Checked by hand against real libraries: SQLite through `#include <sqlite3.h>` (DOCS 12.5), and glibc's `stdlib.h` (strtol bound to `__isoc23_strtol`, so `0b101` reads as 5; `lldiv`). Linux: 383 unit, 215 CLI tests and the `.v2` files pass but packages.v2 (Node 24) |
| 2026-12-04 | 5.6: compiled functions take lists, dicts, structs, callbacks and native pointers (C, C++: `extern`'s types with the block's own typedefs and structs; Rust: slices, `Vec`, `#[repr(C)]` structs, references, `extern "C" fn`), and Rust blocks name Cargo crates with `// crate:` lines (DOCS 11.2, 11.5). The review's 14 confirmed findings are in its box, each with a test that fails on the pre-fix binary. DOCS examples run (11.2's two); the crates one, which downloads `fastrand`, by hand. Linux: 385 unit, 216 CLI tests and the `.v2` files pass but packages.v2 (Node 24) |
| 2026-12-04 | 5.7, first box: a closure keeps only the variables functions of its scope use (`Names.kept` from the resolver, `env::trim` when a held frame is left); the rest go when their scope ends (DOCS 8.2, §5.1, §5.6). Review: 4 confirmed, fixed with tests (did-you-mean and a block's hint in a closure after its scope ended; the recheck after the last closure below a cycle goes, now for anonymous closures too). New tests: `host/closure_trim`, `engines/py/closure_release`, a CLI case |
| 2026-12-04 | 5.7, second box: functions that make closures over their own scope compile as framed code (§5.12): the walker's frame, register code for the body. Closure makers 2-11% faster; the benchmarks within the few percent any new op moves them. Fixed on the way: a closure made in an `op=` the VM hands to the walker crashed (Phase 4's). Review: 3 confirmed, fixed with tests (the collector's pacing, the generator's `kept.clear()`, a block in a walker-run `op=`). New tests: `vm_closures`, `engines/py/vm_closure_release`, `vm_closure_pacing`, a compiler unit test |
| 2026-12-04 | 5.8: `@lua` is a bridged engine on Linux with V2's own adapter (DOCS 5 "Lua", §10.9, §14.6, Lua's columns in §11.3 and §13.5). The custom-engine Lua tests became `@lua` tests (tests/engines/lua, `platform: linux`, a header the harness now takes); the run-engine test stays for Windows and macOS. The review's 9 distinct findings are in its box, each with a test that fails without the fix (swapped out and run). |
| 2026-12-04 | Phase 5 complete on Linux (its box has the checks). Speed against Phase 4's end (ea52ba9), release builds side by side, median of 7: fib 246 → 247 ms, while 145 → 144, calls 181 → 185, closures 221 → 205, lists 128 → 131, dicts 143 → 144, strings 129 → 133, errors 202 → 199, all within 2.5% in instructions, and loop 181 → 203 with the same instructions (4.43G → 4.41G) and 9% more cycles: code placement, as 5.7 measured for one unused op (that build had `while` +13% instead, back to Phase 4's now), so not chased. A first `@lua` block costs 4.8 ms (Python 39, Node.js 23). |
| 2026-12-07 | V2 is Linux only (my decision): no Windows or macOS work, no platform step. Phase 6 planned with my answers: Phase 5 pushed with CI on Linux only, Zig and Go as compiled blocks (only those two: Ruby, Java and C# stay run engines), interpreter speed against Python 3.14, cheaper calls into other languages, startup, then a Linux-only v0.1.0; after it, self-hosting and an idea of mine. Every Phase 6 milestone is pushed when done. Zig and Go are compiled blocks rather than the bridged adapters "Later" named: they are compiled languages, and §15's pipeline gives them in-process calls, the cache, diagnostics, programs and calls back into V2 |
| 2026-12-07 | 6.1: CI on Linux only, Phase 5 pushed. CI's first run of it found cargo's colored `error:` lines unread and rustc 1.56's diagnostics unread (no `$message_type` before 1.70); fixed with tests, and a cargo build's cache entry no longer keeps its path-crate copies. The C-string case of 2.5's review became unit tests (C strings need Rust 1.77). CI green: Python 3.10/3.13, Node 22.13/22, Lua 5.4, Rust 1.56 and stable for `@rust` |
| 2026-12-07 | 6.2: `@zig` as a compiled block (DOCS 11, §15). Types: numbers, text, slices, `extern struct`s by value and by pointer, callbacks, error unions as `ForeignError`; program mode; inner `@import`s; a panic ends the run through the host API's new `fatal`. Program builds 7.6 → 0.2 s with V2's light panic. The review's 7 findings are in its box, each with a test that fails without its fix; one of them, the array size overflow, was in Rust's and C's struct paths too. CI green with Zig 0.14.1 and the latest. |
| 2026-12-07 | 6.3: `@go` as a compiled block (DOCS 11, §15): every Go block with `@export` of a program in one library (Go loads once per process), a package per block and V2's side in a package of its own (`v2go/rt`); numbers, strings, slices, the block's structs, callbacks, a last `error` and panics as `ForeignError`; program mode; `// require:` lines; cgo. Found while building it: Go's runtime ended the process past V2's exit steps on a closed stdout. The review's 10 findings are in its box, each with a test that fails without its fix. CI's Go 1.21 found two differences in how it prints and groups `//line` names, fixed; then green on both jobs. |
| 2026-12-07 | 6.4: interpreter speed. Builtins and methods called from compiled code skip the binder's layers, `push` appends in place, callbacks and literal-default named calls run in a window, ints return without a stall, `sort` of only ints or only strings sorts in place, and the collector skips a walk it doesn't need. Against Python 3.14: lists 0.89, calls 1.03, fib 1.45, closures 1.42, dicts 1.41 (the build before: about 1.37, 1.24, 1.48, 1.80, 1.70); no benchmark slower; the rest of the gap needs redesigns, written in 6.4's box. The review's one confirmed finding (a call refused at the depth limit counted for the collector) and two older 5.1 slips it showed (a due collection skipped after a garbage frame, a garbage frame's strings marked counted) are fixed with tests that fail without them. |
| 2026-12-07 | 6.4's CI green on both jobs. 6.5: calls into other languages. V2 and the Python and JavaScript workers wait awake a moment for the next frame instead of sleeping and waking each call, the watchdog is no longer woken twice a call, and each adapter's per-call work is leaner (one JSON encoder and decoder in py.py, a cached class check in js.js, a Lua JSON parser without per-frame closures). A call: Python 18.8 → 10.3 µs, JavaScript 14.2 → 8.4, Lua 21.6 → 14.9 (−45%, −41%, −31%; the goal was −50%: the gap and what closing it takes are in 6.5's box). The review's 6 findings (clocks a block can mock or freeze, `import select` hiding a project's select.py, a frozen `Error`, one C level more in Lua) are fixed with tests that fail on the build before each fix. |
| 2026-12-07 | 6.6: startup. Where a first block's time goes, per engine: Python spent 11 of its 42 ms compiling py.py, so Python now starts `boot.py`, which runs py.py's code compiled at the first start and kept in `~/.v2/cache/adapters` (owner-only, a file per py.py, Python version, optimization level and column setting): first_py 42.4 → 31.4 ms, both 65.8 → 55.5. JavaScript, TypeScript and Lua unchanged (their adapters compile in about 1 ms). The review's 8 findings (6 bugs: flags, an environment variable sitecustomize saw, a symlinked TMPDIR, a wrong engine name, `.tmp` leftovers) are fixed with tests that fail without each fix. The box waits for my call: py.py's standard-library imports (about 17 ms) stay early so a project's same-named module can't replace them |
| 2026-12-07 | 6.6's CI green on both jobs. 6.7: DOCS, README, `llms.txt` and CONTRIBUTING describe Linux only, INTERNALS marks its Windows and macOS parts unmaintained, and `release.yml` builds the Linux binary only. The 0.1.0 bump stays local until the release run, so `main`'s installer never names an unpublished release |
| 2026-12-07 | 6.5 and 6.6 accepted as they are (calls −45/−41/−31%; Python's early imports stay). Version 0.1.0 pushed and `release.yml` run for the draft release, which I publish. My idea for after Phase 6 written in Later: a JIT, self-hosting and an Actually Portable Executable, starting with two prototypes. |
| 2026-12-08 | v0.1.0 published (the tag at a56b0fa): Phase 6 done. My idea's two prototypes (in `proto/`, not in git): a copy-and-patch JIT (C stencils compiled by clang, copied and patched at run time; values in V2's 24-byte shape, tags, overflow and Ctrl+C checked) ran fib(32) in 25.6 ms, a 10M loop in 14.5 and primes to 100k in 8.3, against V2's 251, 201 and 49 and Python 3.14's 164, 558 and 98; a lean interpreter of the same code took 61, 75 and 43, so V2's calls, not its dispatch, are what fib pays. The APE prototype ran everything V2 needs from the system (Python over pipes, a gcc-built library with callbacks, machine code made at run time, a 256 MiB thread, signals) in one Cosmopolitan file on Linux; Rust built as if for Linux compiled and linked, but its thread-locals, `pthread_attr_t`, `sigaction` and `termios` layouts and raw Linux syscalls don't fit Cosmopolitan, so starting a thread crashed. So Phase 7 is machine code and cheaper calls in today's V2, and self-hosting with the APE comes after it. |
| 2026-12-08 | 7.1: cheaper compiled calls. A compiled call made from compiled code pushes no record (its activation is one: traces and the depth count read both stacks), a declaration remembers its window code, and a return takes the callee out by its pointer. fib −16.5% in instructions (−19% in time), every benchmark fewer; 532 instructions a fib call against the 450 hoped for, the rest being the VM's 36 or so a op, which machine code replaces. Two finders found no bugs; 929 programs and the finders' 1,780 more match v0.1.0. |
| 2026-12-08 | 7.2: machine code for ints and loops (copy-and-patch, INTERNALS 5.13). Code whose loops have a fast path for every op runs as machine code; anything else hands the rest of the run to the VM, whose loop stays as it was. primes 3.8x faster than v0.1.0, loop 2.1x; while only 1.09x (its outer names go through Rust). The review's three findings (the layout check counting toward a collection, a panic in a helper aborting, machine code giving up on functions that do something after their loop) are fixed with tests that fail without them; 5,900 fuzzed and 931 other programs give the same output with and without machine code. |
| 2026-12-08 | 7.3: calls in machine code. Helpers doing the VM's `Call` and `Ret` made fib 18% *more* instructions, so the common case is now machine code itself: per-site caches of the last callee (an epoch moved when a closure is freed or machine code gives up), the outer name read through the frame's slots in place (their layout read at start), the VM's activation pushed and popped by machine code, return addresses by activation index; every other call through a helper, after which machine code goes on (7.2 handed the rest of the run to the VM there). fib 2.4x faster than v0.1.0 (96 ms, Python 3.14 163). Review: two finders, one shared finding (under `ulimit -v` the stack-bound depth is a few calls off the VM's), kept and written into 5.13 |
| 2026-12-08 | 7.4: every op has machine code: a stencil, or a call to the VM's own code for it (`op_arms!`, one text expanded in the VM's loop and in `machine_op`; a function the loop called cost it up to 30%). Copies of strings, lists, dicts, bytes and functions inline, floats through a helper, loops of mostly VM ops left on the VM by a weighing, calls that reach no machine code counted as handing ops over. errors −27%, calls −15% against v0.1.0; 1.3x on calls, closures, lists, dicts and strings is out of machine code's reach (the runtime's own work). Review: two finders, two fixes (a panic's slow path, a drop's order); the collector's run-to-run pacing (older) left for its own change |
| 2026-12-08 | 7.5: Phase 7 done. DOCS' "Is it fast?" and `llms.txt` say V2 compiles its functions and loops to machine code, with numbers against v0.1.0 and Python 3.14: fib 236 → 97 ms (Python 172), loops 5-7x Python's speed, calls 1.06-1.8x, method-heavy code 0.66-2.5x. The tests pass with machine code off and on for every code. |
| 2026-12-08 | After Phase 7 I chose a compiler first (`v2 build`: V2 compiled to C, one file; its design list to me before code) over the whole self-hosting design, which would rewrite V2's 58,000 lines of Rust in V2, and OK'd v0.2.0: the version bumped in a `[release]` commit, the draft release for me to publish. |
| 2026-12-08 | Phase 8 planned with my OK: `v2 build` (native by default, `--ape` with cosmocc), plain V2 first, a built program doing what `v2` does, the compiler in Rust following the walker, a new C runtime; 8.1 design, 8.2 core, 8.3 builtins and modules, 8.4 APE, 8.5 close. v0.2.0's draft is up (release.yml green), for me to publish. |
| 2026-12-08 | 8.2: `v2 build` makes a native program of plain V2 (`src/build/program.rs` writes C from the resolved syntax tree as the walker runs it; `src/build/v2rt/`, a C runtime of about 5,300 lines plus generated Unicode tables, compiled once per compiler into `~/.v2/cache/build/rt-<key>`). Source excerpts, null hints, NameError texts and parameter lists are made at build time from the interpreter's own code and tables. A `finally` is compiled once with a dispatch (each way out compiling it again grew as 3^depth); cycles go to a trial-deletion collector (2,000,000 closure cycles: 12 MB, the interpreter 444 MB). `V2_TEST_BUILD=1` builds every test: 134 of the 171 without blocks pass, the rest need 8.3's builtins. Review: two finders (3,780 differential programs; sanitizer builds), 13 fixes with tests and swap-out proofs: the collector freed garbage another garbage object still read, removed dict keys filled the index until a lookup never ended, the value of a return a finally abandoned leaked, a NUL cut runtime messages short, float ties and Greek final sigma went Rust's other way, `range()`'s count overflowed, big frames overflowed the stack below the guard. Two were the interpreter's own: the VM ran `range(MIN, MAX)` zero times, and `for x in MIN` panicked in its hint. Built programs are slower than v2's machine code on arithmetic loops (fib 363 ms against 98): 8.5's speed box. |
| 2026-12-08 | 8.3: built programs have every builtin but `define_engine` and `engine_available`, `import "x.v2"` (one C function per file, `script_dir()` of an imported file its folder relative to the script's) and every hint the run gives. New runtime files: `io.c` (input, echo off, Ctrl+Z), `json.c` (serde_json's parser step by step, as its messages and positions are what a program sees, and its float writer: ties to even, `1e+16`), `files.c` (the six file builtins with their Linux messages and hints, Rust's `Path` reading of a path), `exec.c` (PATH lookup, a session of its own, threads draining its pipes, the tree killed at the end), `numbers.c` (`int()`'s and `float()`'s hints); Unicode tables gained compositions, alphanumerics and numerics; stdout got a flusher thread (held output out once 100 ms old) and a failed write is the print's IOError. Porting found 8.2 bugs, fixed: lossy UTF-8 of `args()`/`getenv()` (Rust's maximal parts), `trim` without U+1680 and U+205F, `float("inf\0x")` read as inf, a failed stderr write not raised, stop signals ignored at start no longer ignored, temp folders left in the build cache. Checked against `v2 FILE`: 3,337 JSON texts, 20,111 stringify lines, 374 file and 57 `exec` cases, 8,088 number-hint lines, all the same; every test without blocks passes built (170; 456 hold blocks, `extern` or engine builtins, or are Windows'). Review: two finders (I/O; JSON, modules, hints and the core), each finding reproduced and fixed with a test that fails without it: Ctrl+C while stdout's reader stopped reading hung, then wrote the output twice (the handler now takes the output lock, writes for at most 500 ms, and kills `exec`'s session too); closed standard streams (opened on /dev/null at start, as Rust's runtime does); V2's own report to a broken stderr exited 141; three messages cut at a NUL; a linked script's program went next to the link's target; a C compiler out of memory was called an internal error. One finder's command was refused (killing leftover processes found by name); I checked Ctrl+C during `exec` myself: nothing left in its session. Left for 8.5: the generated C is about 44 times the script, and gcc needs about 2 GB for an 8,000-line script |
| 2026-12-08 | 8.4: `v2 build --ape app.v2` makes `app.com`, one Actually Portable Executable, with the first `cosmocc` on PATH (none: what to install, exit 3); Cosmopolitan compiles each runtime file for x86-64 and ARM64. hello: 1.6 MB against the native 393 KB, built in 190 ms once the runtime is (3.0 s the first time; native 48 ms and 2.5 s). A shell runs it (`execve` alone refuses it; `--assimilate` makes it a plain program). What Cosmopolitan did differently, fixed: its own OS error texts (`errnos.h`: glibc's, made once from glibc 2.44), `script_dir()` naming its loader's folder, no `waitid`, no raw `getdents64`. `V2_TEST_BUILD=ape`: the 170 tests without blocks pass as APEs, and still built natively. Review: one finder on the APE and the stop path, each finding reproduced and fixed with a test that fails without it: `/zip` paths reached the APE's own zip (Cosmopolitan's view of it); Ctrl+C left `exec`'s `set -m` jobs running in the APE (its handler can't read `/proc`: a sweeper thread does it); the APE printed `exec`'s result after a Ctrl+C (the signal ran on a pipe reader's thread: now only the program's thread takes stop signals); and, in both builds, Ctrl+C didn't put the terminal's settings back or show the cursor, and `exec`'s programs got the environment in the program's own order, with any repeated name repeated (the run gives each name once, sorted). Documented instead: under an APE, `exec` of a broken or foreign binary is Cosmopolitan's (`ape error`, 127), `~name` knows only `/etc/passwd`'s users, `getenv("_")` is null, and float `**` can differ in its last digit. One check was refused (a program whose working folder is removed under it) and not done. |
| 2026-12-09 | 8.5, Phase 8 done. Built programs keep in C variables the scopes no closure can see into (loop and `if` bodies, and whole functions that make no closure, whose calls with exactly their positional arguments make no frame); the walker's by-name paths run on frames made from those variables for the call, so every message stays the same. `+ - * %` and comparisons of ints are computed in C under a guard (else the general code runs), floats take `v2_bin`'s inline path, and values are copied field by field (a whole 16-byte copy stalled on store forwarding: fib 535M cycles to 361M). Every benchmark runs faster built than `v2 app.v2` with its machine code (built/run, ms): fib 72/99, loop 14/93, while 27/136, calls 73/128, closures 59/163, lists 47/86, dicts 60/121, strings 95/114, errors 34/138, primes 5.8/12.9, floats (new) 23/221, an empty script 0.4/1.1. Smaller: a file's top level is cut into C functions of about 16 KB (gcc's time and memory grew faster than one huge function's size) and each source line's text is kept once for all its error sites: 8,000 lines of top-level code build in 27 s with 515 MB of gcc (8.4: 88 s, 2.3 GB), 8,000 lines of functions in 29 s with 519 MB (34 s, 740 MB); the C is about 25 times the script (27 in 8.4 for the same scripts). hello is 407 KB, built in 44 ms once the runtime is (2.5 s the first time). CI runs every test built on both jobs; `bench/diff.py --build-b` compares runs with built programs (4,000 generated programs, none differ). Review: one finder (1,450 programs, 380 of them under ASan and UBSan) found one difference, fixed with a test that fails without it: a condition that is arithmetic (`if x % 2`) made the C compiler refuse the program (a brace opened only for comparisons). Deep recursion with named arguments stops earlier under a debug `v2` (its own stack frames), not a release one. |
| 2026-12-09 | Phase 9 planned with my OK: no release and no self-hosting until V2 is clearly fast. 9.1: `bench/compare.py` puts V2 next to Python 3.14, Node 24 and C (ports in `bench/ports/`), with two realistic programs, `text` (words counted and sorted) and `jsonio` (records to JSON and back). The baseline, ms, `v2`/built/Python/Node/C: fib 102/74/163/32/2.6, loop 91/15/470/24/4.8, while 139/28/667/23/4.9, primes 13/6/96/19/4.9, floats 223/23/285/21/4.8, calls 129/72/135/17, closures 157/60/95/24, lists 83/47/79/63, dicts 121/62/76/24, strings 115/97/287/53, errors 138/34/230/93, text 208/101/116/66, jsonio 121/84/63/47. `v2` is slower than Python on closures (1.7x), dicts (1.6x), text (1.8x) and jsonio (1.9x), and Node beats it everywhere; profiles: a top-level loop's variables go through helper calls (floats: 66% of the time), dict loops stay on the VM, SipHash without a cached hash, method dispatch and argument Vecs. 9.2 and 9.4 got targets for these. |
| 2026-12-09 | 9.2, first part (box open): `json_parse` builds V2 values straight from serde_json's parser and `json_stringify` writes them straight through it (no serde_json tree in between; the same errors and positions): jsonio 121 → 77 ms (Python 63). The VM reads `len(x)`, `d.get(k)`/`d.get(k, x)`, `xs.push(…)` and `xs[i]`/`d[k]` without a Vec, the binder or `index_step`, falling back to them for anything else; machine code tries `xs[i]`/`d[k]` before the VM's op. dicts 121 → 115, text 208 → 173. Measured on the way: Phase 7's machine code is now worth almost nothing over the VM (fib 497M against 498M cycles, loop 440M against 448M); the cost is each op's own work in Rust (values moved through memory, `Result`s of values, `RefCell` borrows, reference counts), several hundred instructions for an index or a method call. A `repr(C, u8)` `Value` (every payload at 8) made copies aligned but cost 8-10% on closures, strings and dicts: reverted. Checked: 1,616 programs (the tests and 1,000 generated) the same as 8.5's binary; tests/host/fast_paths.v2. |
| 2026-12-09 | 9.2 closed with its gap (the box says it); 9.3 and 9.4 folded into 9.5 and 9.6, my call. 9.5 done: native code (INTERNALS 5.14). A function or loop that works only on numbers, bools and null, once it has run 1,000 times, is turned from its VM ops into C for the types its values have there (a C function for each callee and its argument types, results found to a fixed point), compiled by cc, gcc or clang in the background (by a shell that renames the library into place and outlives the run), cached in ~/.v2/cache/native, and run from a `Native` op at the function's start or the loop's head (kept only where native code may run, else taken out: other code is what it was). It works on copies and bails, changing nothing, where V2 would raise or can't be sure (an overflow, a division by zero, `**` at its edges, a call deeper than the VM allows), and the VM runs on from the same op. Warm (bench/compare.py now times after one uncounted run): fib 101 → 9.4 ms (Python 162, Node 32, C 2.5), loop 91 → 3.6 (C 4.7), while 139 → 3.6, primes 13 → 5.7, floats 223 → 5.8; a first run, while it compiles: fib 39, loop 35, while 32, primes 14, floats 34. The other benchmarks run the same instructions as before. Checked: every .v2 test under `V2_TEST_NATIVE=now` (a CI step now); 1,617 programs (the tests and 1,000 generated) and 3,000 generated number programs (a scratch generator; 2,782 native libraries made) the same with native code and without; tests/host/native/{bails,numbers,types}.v2. The review (one finder) found three, each fixed with a test that fails without the fix: native recursion went deeper than the VM allows under ulimit -v (now counted as the VM counts, `VM_FRAME` a call), a big C frame could overflow the real stack (each native call checks the stack guard's line), and an outer name holding null made C that didn't compile. Found on the way: a local of two types written back empty at a loop's exit (refused now); `@c`'s compiler probe could panic where no thread can start (cc, gcc, clang on PATH instead); polling a compile cost 5 µs a time. Gaps: calls 139 ms (named arguments aren't native code), closures, containers and text as 9.2 left them: 9.6's. |
| 2026-12-09 | 9.6 done. Typed code in built programs (INTERNALS 23.2, `build/typed.rs`): 5.14's native code made at build time from the syntax tree, for functions of a file's top level and loops that only work on numbers, bools and null, on types guessed from declarations and calls, checked where the code starts (each name's tag, that a called name holds its function, no constant assigned), bailing with nothing written back where the general code would raise; calls counted as 5.9 counts them, with the stack guard's room over the general code's frames (`v2_typed_room`). Built (ms, before → after): fib 73 → 8.2, loop 15 → 3.1, while 28 → 3.4, primes 5.9 → 5.0, floats 24 → 4.9. The C of a big program is split into files (`prog.h`, tables, typed code, the functions one file per core) compiled at once, the runtime's objects too: 8,000 lines of top-level code build in 3.3 s, of functions in 4.3 s (29 s and 40 s), the runtime in 0.4 s (2.5 s). `v2 FILE` for a script `v2 build` can build runs its program from `~/.v2/cache/run` (23.5), keyed by this v2, the folder and every file's text; a run of 50 ms or more without one builds it in the background (nice 10, its own session, `V2_BUILD_FOR_RUN`: each file's folder its `script_dir()`), and the next start `exec`s it. Warm, `v2` against Python: calls 67/132, closures 60/95, lists 49/77, dicts 61/73, strings 95/287, errors 34/220, text 101/114, number code as 9.5 (fib 9.4, which stays under 50 ms, so on the interpreter); jsonio 87/63 stays a gap. Checked: every .v2 test through the cached program (`V2_TEST_BUILT_RUN=now`, a CI step now) and built; 1,174 tests and generated programs and 1,500 generated number programs the same built as run; tests/host/native/typed.v2 and run.rs tests for the depth limit under ulimit -v (proven by swapping the room check out), the split build and the cache. The review (one finder, 750 fuzzed programs and hand cases) found two, each fixed with a test that fails without it: a script naming an engine builtin other than in a call changed its output once cached (a built program's NameError), and a cached program could be built from other files than the run read (a script that writes a module it then imports; a file edited right after a run): now such scripts aren't cached and a run's build checks the files it read hash to the run's name. Left: number code whose types can't be guessed at build time (an argument from a call of unknown type) stays general code built, where the interpreter's 9.5 code would see the real types; two older bugs offered as their own tasks (a relative HOME breaks `v2 build`'s link; a deep recursion under ulimit -v 20 MB crashes a built program). |
| 2026-12-09 | 9.7 done (9.8 is optional and waits for my choice). Phase 9's table is in 9.7, DOCS ("Is it fast?") and llms.txt, now with Node and C beside Python. Differential checks (`bench/diff.py`, a debug `v2`), none differ: every test and 1,000 generated programs run against their cached programs (`V2_TEST_BUILT_RUN=now`), and with native code against without; 1,500 generated number programs (overflow, `% 0` and type changes mid-loop, so they bail) built, cached and native against the plain run; every test and 2,000 generated programs built against the run (the only differences are the 446 tests `v2 build` refuses, blocks and `extern`). ch. 21 got rows for native code that fails to compile, a script's program that fails to build, files that change during that build and a program that can't start, each with a test (two swapped out and failing without their check); debug builds now mark a failed background native compile as release builds do, instead of panicking (`V2_TEST_NATIVE=now` still panics, and CI runs every test with it). |
| 2026-12-09 | 9.8 done, Phase 9 done. Of the three options (a builtin on forked copies of the program, threads with memory of their own, nothing) I took the first: `parallel(items, f, workers: null)` (DOCS 3.11, INTERNALS 5.15, `runtime/parallel.rs`, `v2rt/parallel.c`) forks one copy per core; copies take items in order from a shared page and send back each result (as bytes only this binary reads: data and errors), its stdout and its stderr (memfds), so the run gives a loop's results, output order, first failure (its place and trace) and exit code. A copy reads no stdin, runs no block and reaches no worker (`Error`), ends by `_exit`, and has a watchdog of its own, so Ctrl+C stops what it started. 16 items of 1 s each: 16.1 s as a loop, 1.8 s (16 threads, 8 cores); a copy costs 0.4 ms (1.2 ms for 16). Checks: tests/host/parallel/ (run, built and as cached programs), engines/py/parallel.v2, run.rs Ctrl+C and full-stdout tests (both swapped out and failing without their fix), and 1,500 generated programs against a loop (debug, release and built), none differ. The review found four things, fixed: DOCS said items never see each other's changes (a copy runs several, so a later one may; a module first imported in `f` runs once per copy: said now), built programs named the wrong path to a function in an error's data (a test that fails without the fix), a stdout that couldn't be written raised at the call instead of at the run's end (the flush before forking is now the one before a child: a test that fails without it), and two small differences between the runtimes. A new builtin moves the collector's pacing by one slot: collector_machine_code.out says 49974 (machine code, the VM and the walker agree). Untested: a copy's panic (exit 101 path), forks racing native compiles, Ctrl+Z. Found on the way, older: a compiled block's `printf` without a newline isn't followed by a line break before an uncaught error's report (offered as its own task). |
