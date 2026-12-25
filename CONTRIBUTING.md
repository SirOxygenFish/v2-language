# Contributing to V2

Thanks for helping. V2 is a small project, so the rules are short.

## Reporting a bug

Open an issue and pick "Bug report". The most useful report has:

- the smallest `.v2` script that shows the problem (and any `.py` or `.js` files it imports),
- what you expected, and what happened, with the whole error message,
- the output of `v2 doctor`: it shows V2's version, your system, and which languages (Python,
  Node.js, the compilers…) V2 found.

`v2: internal error: …` (exit code 101) is always a bug in V2, whatever the script does. So is a
message that doesn't tell you what went wrong or what to do about it. A question about how to do
something is welcome as an issue too.

## Building and testing

V2 builds and runs on Linux on 64-bit Intel/AMD (x86-64) only. You need Rust (stable), a C
compiler and `make`, as in [README.md](README.md#build-from-source), and for the engine tests Python
3.10+, Node.js 22.13+, Lua 5.4+, g++, Zig 0.14+ and Go 1.21+ (tests that need a missing one are
skipped and listed as `SKIP`).

```bash
cargo build                    # target/debug/v2
cargo test                     # the unit tests and tests/run.rs (below)
cargo clippy --all-targets     # must print no warnings
# the .v2 tests again, as CI runs them: built with `v2 build`, then by `v2 FILE` as built programs
V2_TEST_BUILD=1 cargo test --test run -- v2_files
V2_TEST_BUILT_RUN=now cargo test --test run -- v2_files
```

`cargo test` runs the unit tests and `tests/run.rs`: every `.v2` file under `tests/`, which must
print its `.out` file; the command-line tests; and every example in DOCS.md, README.md and llms.txt,
which must print what the docs say (`tests/docs/`; its `skip.txt` lists the ones that don't run,
with the reason). CI runs the same with current tools, and with the oldest supported Python,
Node.js, Rust (for `@rust` blocks), Zig and Go, for every push. `tests/install/smoke.sh` installs a
release archive into a fresh home folder and follows README.md's quickstart word for word;
`paths.sh` checks what the install script does with shells, settings and odd inputs (the release
workflow runs both).

## Changing V2

- [DOCS.md](DOCS.md) says what V2 does, [INTERNALS.md](INTERNALS.md) how it does it, and
  [ROADMAP.md](ROADMAP.md) in what order. The docs are the spec: when the code and the docs
  disagree, fix one of them on purpose, in the same change.
- Every fix comes with a test that fails without it.
- Keep V2 small. It is a glue language: what Python or npm already does well belongs in a block.
- Before starting something big, check the roadmap: phases go in order.
