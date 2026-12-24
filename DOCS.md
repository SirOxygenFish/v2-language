# V2 — one script, every language

> **V2 runs on Linux** (64-bit Intel/AMD). v0.1.0-alpha.2 was the last build for Windows and macOS.
> How it works under the hood is specified in
> [INTERNALS.md](https://github.com/SirOxygenFish/v2-language/blob/main/INTERNALS.md).

---

## Contents

1. [What V2 is](#1-what-v2-is)
2. [Getting started](#2-getting-started)
3. [The host language](#3-the-host-language)
4. [Embedded blocks](#4-embedded-blocks)
5. [Languages](#5-languages)
6. [Sharing functions: `@export` and `import`](#6-sharing-functions-export-and-import)
7. [Importing foreign packages](#7-importing-foreign-packages)
8. [Cross-language calls and callbacks](#8-cross-language-calls-and-callbacks)
9. [Values across the boundary](#9-values-across-the-boundary)
10. [Errors across the boundary](#10-errors-across-the-boundary)
11. [Compiled blocks](#11-compiled-blocks)
12. [Native libraries: `extern`](#12-native-libraries-extern)
13. [Custom languages](#13-custom-languages)
14. [Project file: `v2.toml`](#14-project-file-v2toml)
15. [Command line](#15-command-line)
16. [Security and trust](#16-security-and-trust)
17. [Cookbook](#17-cookbook)
18. [Appendix](#18-appendix)

---

## 1. What V2 is

V2 is a small **glue language**. You write the *orchestration* in V2, and the heavy lifting in
whatever language already has the best library for the job:

- **Python** for data, science, machine learning and scripting libraries,
- **JavaScript / TypeScript** for the npm ecosystem,
- **C, C++, Rust, Zig and Go** for speed and native libraries.

V2 lets those languages live in **one file**, call each other, and share functions with
`@export` / `import`. The host language itself is deliberately tiny: if Python or npm already
does something well, V2 borrows it instead of reinventing it.

### A taste

```v2
// Pull a function straight out of Python's standard library.
import { mean } from py.statistics

// A Python block that defines functions for the rest of the file.
@py stats {
    def spread(xs):
        return max(xs) - min(xs)
    @export { spread }
}

// A JavaScript block for the hot path: its function is called like any other.
@js fast {
    function sumSquares(n) {
        let s = 0
        for (let i = 1; i <= n; i++) s += i * i
        return s
    }
    @export { sumSquares }
}

import { spread } from stats
import { sumSquares } from fast

let data = [3, 8, 1, 9, 4]
print("mean ${mean(data)}, spread ${spread(data)}")
print("sum of squares to 1000: ${sumSquares(1000)}")

// Blocks are expressions too: the last expression is the value.
let top = @py(data) { sorted(data, reverse=True)[:2] }
print(top)   // [9, 8]
```

C, C++, Rust, Zig and Go blocks, compiled once and cached, join them in the same way.

### Not in V2

V2 has no classes, structs, enums, traits, `match`, destructuring, generators, async/await,
macros, decorators, type annotations, tuples, sets, comprehensions, pipes, bitwise operators or
`defer`: write that part in a language that has it — that is exactly what V2 is for.

---

## 2. Getting started

### Install

[README.md](README.md#install) has the one-line install command and how to build from source
(`cargo install --path .` in a clone of the repository, which needs Rust and a C compiler: V2
bundles libffi, which is written in C). The binary is called `v2`. The one in
[Releases](https://github.com/SirOxygenFish/v2-language/releases) needs glibc 2.35 or newer (Ubuntu
22.04, Debian 12, Fedora 36 or later) and nothing else installed; on an older system, build from
source. Each language you embed needs its own toolchain (`python`, `node`, `gcc` or `clang`,
`rustc`, `zig`, `go`, `lua`; see [chapter 5](#5-languages)). `v2 doctor` shows what V2 can find.

#### What the install script does, and its settings

It downloads from this repository's
[Releases](https://github.com/SirOxygenFish/v2-language/releases), checks the file's SHA-256, runs
`v2 --version` to make sure it works on your computer before it replaces anything, and tells you if
another `v2` comes first on your PATH. Running it again updates V2 (with the same `V2_INSTALL_DIR`,
if you used one). Settings:

| Setting               | Does                                                          |
| --------------------- | ------------------------------------------------------------- |
| `V2_INSTALL_DIR`      | install into this folder instead                              |
| `V2_NO_MODIFY_PATH=1` | leave PATH alone (`true` and `yes` work too)                  |
| `V2_VERSION`          | install another release, such as `v0.2.0` (not with `V2_ARCHIVE`) |
| `V2_ARCHIVE`          | install from a file you downloaded (a `.sha256` file next to it is checked) |

With the one-liner, a setting goes after the pipe, where `sh` sees it:
`curl -fsSL https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh | V2_INSTALL_DIR=~/bin sh`.

To install from files you downloaded: get the archive from
[Releases](https://github.com/SirOxygenFish/v2-language/releases) (and its `.sha256`, to have it
checked), and save the script from the address in the one-liner
([install.sh](https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh)) into
the same folder. Then, in that folder:

```bash
cd ~/Downloads
V2_ARCHIVE=v2-x86_64-unknown-linux-gnu.tar.gz sh install.sh
```

#### Install by hand

Download `v2-x86_64-unknown-linux-gnu.tar.gz` from
[Releases](https://github.com/SirOxygenFish/v2-language/releases) and unpack it: the folder
inside has `v2`, README.md and DOCS.md, the whole language. Put `v2` in a folder that is on your
PATH.

### Hello, world

```v2
print("Hello, world!")
```

```bash
v2 hello.v2
```

A V2 file runs top to bottom. There is no `main()` function. Arguments after the file name are
available through `args()`:

```bash
v2 greet.v2 Ada
```

```v2
let who = args().get(0, "stranger")
print("Hello, ${who}!")
```

### Check your toolchains

```text
$ v2 doctor
LANGUAGE  STATUS   VERSION  FROM  COMMAND
py        ok       3.12.3   PATH  /usr/bin/python3
js        ok       22.14.0  PATH  /usr/bin/node
ts        ok       22.14.0  PATH  (js language, built-in type stripping)
c         ok       13.3.0   PATH  /usr/bin/cc
cpp       ok       13.3.0   PATH  /usr/bin/c++
rust      ok       1.91.1   PATH  /home/me/.cargo/bin/rustc
...
config file: none
v2 0.3.0 (VEP/1), linux x86_64
ready: py, js, ts, c, cpp, rust, ...
```

A language that isn't found, or is too old, gets a note with what installs it (`ruby`, `java` and
`cs` get one without that), and the last lines say what that means for your scripts:

```text
notes:
  js: not found; install: https://nodejs.org/en/download (distro packages may be older than 22.13); installed where PATH doesn't look: [lang.js] program in v2.toml, or V2_LANG_JS
  ts: not found; install: https://nodejs.org/en/download (distro packages may be older than 22.13); installed where PATH doesn't look: [lang.js] program in v2.toml, or V2_LANG_JS
config file: none
v2 0.3.0 (VEP/1), linux x86_64
ready: py
not ready: js, ts (see the notes); scripts that don't use them still run
```

With `PYTHONHOME`, `PYTHONPATH`, `NODE_OPTIONS` or `LUA_INIT` set, which Python, Node.js or Lua
reads as it starts, or under a memory limit (`ulimit -v`) that may be too low (under 2 GB for Node.js, 256 MB for
Python), doctor also starts the program (Python imports the standard modules V2's worker uses;
`node -e 0`, `lua -e ""`): one that can't is `broken`, and its note names
the variable to unset or fix, or the limit to raise. A `PATH` entry that starts with `~` (from a
quoted `export PATH="~/.nvm/…/bin:$PATH"`) is one only bash expands: V2 skips it, as other
programs do, and when it holds the program, doctor's notes (and the error, when nothing else is
found) say to write `$HOME/…` instead.

### A project

A folder with a `v2.toml` is a V2 project (see [chapter 14](#14-project-file-v2toml)). Projects
are optional — a single `.v2` file works on its own.

```toml
[python]
venv = ".venv"      # use this virtual environment's python and packages
```

```bash
v2 main.v2      # V2 finds the v2.toml in the script's folder or a parent folder
```

### Coming from Python or JavaScript

| Python, JavaScript                        | V2                                              |
| ----------------------------------------- | ----------------------------------------------- |
| `def f(x, y=2):`, `function f(x, y = 2) { }` | `func f(x, y = 2) { ... }`                   |
| `lambda x: x * 2`, `x => x * 2`           | `x => x * 2`, `(a, b) => a + b` (a named func has a `{ }` body) |
| `function (x) { ... }` (several statements) | `x => { ... }`                                |
| `import util`, `import ... from "./util.js"` (a file of yours) | `import "./util.v2" as util`, then `util.f()` |
| `x = 1`, `var x = 1`, `let x = 1`         | `let x = 1` (and `const` for a constant)        |
| `True`, `False`, `None`, `null`, `undefined` | `true`, `false`, `null`                      |
| `and`, `or`, `not`                        | `&&`, `\|\|`, `!`                                |
| `f"{x}"`, `` `${x}` ``                    | `"${x}"` (a `'…'` string keeps `${x}` as text)   |
| `elif`, `else if`                         | `elif`                                          |
| `i += 1`, `i++`                           | `i += 1`                                        |
| `while x < 3:`, `while (x < 3) { }`       | `while x < 3 { ... }`                           |
| `for i in range(3)`                       | `for i in 0..3` (0, 1, 2), or `for i in range(3)` |
| `xs.append(x)`, `xs.push(x)`              | `xs.push(x)`                                    |
| `len(xs)`, `xs.length`                    | `len(xs)`                                       |
| `", ".join(xs)`, `xs.join(", ")`          | `xs.join(", ")`                                 |
| `s.strip()`, `s.trim()`                   | `s.trim()`                                      |
| `a // b`, `Math.floor(a / b)`             | `div(a, b)` (`//` starts a comment)             |
| `f(x, key=1)`                             | `f(x, key: 1)` (a V2 word works as the name too: `df.agg(func: "sum")`) |
| `f(**opts)`, `f(...opts)` with a dict     | named arguments come by name; for a dict of them, call it in a block: `@py(f, opts) { f(**opts) }` (`...xs` spreads a list only) |
| `{**a, **b}`, `{...a, ...b}`              | `let c = a.copy()`, then `for k, v in b { c[k] = v }` |
| `for k, v in d.items():`                  | `for k, v in d`, for a dict or a handle with `items()` such as a pandas Series (V2 never unpacks pairs: over a list, two variables are the index and the item) |
| `try: … except E as e:`, `catch (e) { }`  | `try { ... } catch e { ... }`                   |
| `raise ValueError("bad")`, `throw new Error("bad")` | `throw error("ValueError", "bad")`, or `throw "bad"` |
| `print(x, end="")`, `process.stdout.write(x)` | `print(x, end: "")`                         |
| `print(x, file=sys.stderr)`, `console.error(x)` | `print(x, stderr: true)`                  |
| `open(f).read()`, `fs.readFileSync(f, "utf8")` | `read_file(f)`, and `write_file(f, text)`  |
| `sys.exit(1)`, `process.exit(1)`          | `exit(1)`                                       |
| `sys.argv`, `process.argv`                | `args()` (what follows the file: `v2 x.v2 a b`); `args().get(0, "out.txt")` for one that may be missing |
| `input()`, `getpass.getpass()`            | `input()` (`null` at the end of input); a number: `int(input("Age: "))`; a password, not shown as it is typed: `input("Password: ", echo: false)` |

More of V2, in short:

- **Functions:** `int`, `float`, `str`, `round` (ties to even, as in Python: `round(2.5)` is
  `2`), `abs`, `min`, `max`, `sum`, `type`, `len`,
  `range` (a list, except as what a `for` loop goes over), `from_json` and
  `to_json(x, indent: 2)`, `sleep(seconds)`, `time()` (seconds, as a float),
  `print(a, b, sep: ", ")`.
- **Files and programs:** `read_file(path)`, or `read_file(path, binary: true)` for bytes;
  `write_file(path, data)`, with `append: true` to add to the end; `exists`, `list_dir`, `make_dir`,
  `remove_file`, `env` (V2's own environment: a variable a block sets, with dotenv's `config()` or
  `os.environ`, stays in that language). `exec(["git", "status"], input: text)` runs a program
  without a shell and returns `{code, stdout, stderr}`, its output as text and all of it in memory.
  A program that can't start is an `IOError`. To walk folders, or tell a file from a folder, use
  Python's `os.walk` in a block, whose loop unpacks:
  `@py(d) { import os; [os.path.join(r, f) for r, _, fs in os.walk(d) for f in fs] }` lists the
  files below `d`. A file's size and modification time come from Python too:
  `import { getsize, getmtime } from py.os.path` (`getmtime` is seconds since 1970, as `time()` is).
  File paths are relative to the folder you run `v2` from; for a file next to the script,
  `read_file("${script_dir()}/data.csv")`. They are taken as written: `~` and `$HOME` are a shell's,
  so a path whose first part is one is an error: write `env("HOME")` instead
  ([3.11](#311-builtins)).
- **Strings** have `split`, `lines` (`\r\n` and `\r` endings too), `upper`, `lower`, `replace`,
  `trim`, `starts_with`, `ends_with` and `index_of` (`upper`, `lower` and `sort` are the same in
  every locale: for a language's own, see [3.5](#35-strings)); **lists** `push`, `pop`, `insert`,
  `sort(key: f, reverse: true)` and `reverse` (they change the list and return `null`, except `pop`,
  which returns the item), `map` and `filter` (they return new lists), `join`, `index_of`,
  `get(i, default)` (the default past the end, where `xs[i]` is an `IndexError`) and `copy`;
  **dicts**, whose keys are strings, `keys`, `values`, `get`, `remove` and `copy`. Lists and strings
  slice as `xs[1:3]`, and `x in xs`, `key in d` and `"lo" in "hello"` test membership.
- **Syntax:** `cond ? a : b` picks a value, `a ?? b` is `b` when `a` is `null`, `x?.y` is `null`
  when `x` is, `**` is a power; `"${x:.2f}"` formats a number (`:.Nf` is the only format: pad with
  `" " * n`, and for another, such as `:.3e` or `:,`, format it in a block:
  `@py(x) { f"{x:.3e}" }`); in `"…"`, `\n`, `\t`, `\\`, `\"` and `\u{e9}` are escapes, and
  `r"C:\new"` keeps its backslashes; a `"""` at the end of a line starts a string of several lines;
  a caught error has `e.type` and `e.message`.
- **What V2 doesn't have built in** comes from the languages: random numbers with
  `import { randint, choice } from py.random`; a program with a time limit with
  `@py(cmd) { __import__("subprocess").run(cmd, capture_output=True, text=True, timeout=5).stdout }`
  (exec has none: a program that never ends holds the script). To check a folder of scripts, loop
  in the shell: `ok=0; for f in *.v2; do v2 check "$f" || ok=1; done`; a CI job then ends with
  `exit $ok`, so an error in any file fails it.
- **Other `.v2` files:** their top-level names not starting with `_` are imported as a snapshot
  taken when that file finished running: read state that changes through its functions.
- **Blocks** can't see V2's variables: pass them in, as in `@py(data) { sum(data) }`. The last
  expression of a `@py`, `@js` or `@ts` block is its value
  ([4.5](#45-getting-values-out-blocks-as-expressions) has the other languages). A `@py` block that
  ends in an assignment, `def` or `import` has the value `null`; using the value of one that ends in
  a `with`, `for`, `if` or `try` statement is an error: put the value on a last line of its own. A
  block is one line, `@py { 1 + 2 }`, or its code starts on the line after the `{` and its `}`
  stands on a line of its own; inside a larger expression it goes in parentheses, `(@py { 1 }) + 2`.
  A `@js` block whose value is an object literal needs them too, `@js { ({a: 1}) }`, or JavaScript
  reads the braces as code; and in a `@js` block of several lines, end a line with `;` when the next
  one starts with `(`, `[` or a backtick, or JavaScript joins the two. What a block exports, another
  block imports with an `@import` line written inside it, as V2 code does with `import`. A block
  with `@export` runs when its language is first needed, so what its top level prints comes then, or
  never: do such work in a block without `@export`. `sys.argv` and `process.argv` in a block are
  V2's worker's: pass the script's in, `@py(a: args()) { ... }`. For code whose braces V2 can't
  match, a block can use a fence instead: three backticks after the header, and three backticks
  alone on the line that closes it.
- **From the shell:** `$1` is `args()[0]`, `$(cmd)` is `exec([...]).stdout.trim()` and `$?` its
  `.code`. `exec` starts one program, not a shell, so for a pipe, a glob, `cd dir && make` or
  `VAR=x cmd`, start a shell: `exec(["sh", "-c", "cd build && make"])`. It returns when the program
  ends, with all its output; to see the output as it comes, run the program from a `@py` block with
  `subprocess.run` (what it prints goes to standard error). In a `@py` block, `shutil.rmtree(path)`
  removes a folder, `os.replace(a, b)` renames or moves a file, and `shutil.copy2(a, b)` copies one.
  `read_file("/dev/stdin")` reads the rest of standard input at once, after what `input()` read
  (line by line: `input()` in a loop until it gives `null`), and `write_file("/dev/stdout", data)`
  writes text or bytes after what `print` wrote. A program `exec` starts has no terminal, so it
  can't ask for a password (`sudo -n`, ssh keys and git's credential helpers don't need one) or show
  a full-screen program such as `vi`. What it starts stops when it ends: to leave a job running,
  `exec(["setsid", "-w", "sh", "-c", "job > job.log 2>&1 < /dev/null &"])`. Pass values to `sh -c`
  as arguments, not inside the command: `exec(["sh", "-c", "cd \"$1\" && make", "sh", dir])`.

---

## 3. The host language

The host language is small on purpose: variables, functions, control flow, lists, dicts,
strings, errors and modules. Everything else comes from the languages you embed.

### 3.1 Lexical basics

```v2
// line comment
/* block comment */

let a = 1
let b = 2; let c = 3        // `;` is optional; use it to put statements on one line

let total = a +
            b +             // a line ending in an operator continues
            c
let names = [
    "ada",                  // open brackets continue across lines
    "grace",
]
let loud = names
    .filter(s => s.starts_with("a"))           // a line starting with `.` continues
    .map(s => s.upper())
```

A statement ends at the end of a line **unless** a `(`, `[` or dict `{` is still open, the line
ends with an operator, a comma or `=>`, or the next line starts with `.` or `?.`. A line that is
only an expression must be a call or a block, so `x == 1` meant as `x = 1`, or a line starting
with `-` meant to continue the previous one, is caught as a `SyntaxError`.

Source files are UTF-8 (a BOM is fine); any other encoding is a `SyntaxError` that says to save the
file as UTF-8 (and names UTF-16 or UTF-32, for a file in one). Identifiers are letters,
digits and `_`, not starting with a digit. Keywords are listed in the [appendix](#keywords).

A first line that starts with `#!` is skipped, so a script can run as a program:
make `#!/usr/bin/env v2` its first line, mark it once with `chmod +x hello.v2`, then run
`./hello.v2` (its arguments follow, as after `v2 hello.v2`). Anywhere else, `#` is an error:
comments start with `//`.

### 3.2 Values

| Type     | Examples                         | Notes                                                    |
| -------- | -------------------------------- | -------------------------------------------------------- |
| `null`   | `null`                           | "nothing"                                                |
| `bool`   | `true`, `false`                  |                                                          |
| `int`    | `42`, `-7`, `1_000_000`, `0xff`  | 64-bit; overflow is a `ValueError`, never silent wrap-around. Decimal and hex (`0x`) literals only |
| `float`  | `3.14`, `1e-3`, `2.0`            | 64-bit IEEE                                              |
| `str`    | `"hi"`, `'hi'`, `"${x}"`         | Unicode text, immutable                                  |
| `bytes`  | `b"\x00\xff"`                    | raw binary data, immutable                               |
| `list`   | `[1, "two", 3.0]`                | ordered, mutable                                         |
| `dict`   | `{name: "Ada", "age": 36}`       | string keys, keeps insertion order, mutable              |
| `func`   | `x => x * 2`                     | V2 functions, and foreign functions you imported         |
| `handle` | (from foreign code)              | a live object inside another language — see [9](#9-values-across-the-boundary) |
| `error`  | `error("ValueError", "bad")`     | structured error value — see [3.9](#39-errors)           |

`type(x)` returns the type name as a string: `type(3)` is `"int"`, `type([])` is `"list"`.

`str(x)` and `print` show strings inside containers quoted, and whole-number floats keep their
`.0` (from `1e16` on, and below `0.0001`, they print in exponent form: `1e16`, `1e-5`): `print({k: [1, "a", 2.0]})` shows `{"k": [1, "a", 2.0]}`, while `print("a")` shows `a`.

**Truthiness.** `null`, `false`, `0`, `0.0`, `""`, `b""`, `[]` and `{}` are *falsy*. Everything
else, including every handle, is *truthy*.

**Lists and dicts are shared, not copied.** Assigning or passing a list gives another name for the
*same* list, like in Python and JavaScript. Use `.copy()` for a copy (a *shallow* one: lists
inside the copy are still shared).

```v2
let a = [1, 2]
let b = a
b.push(3)
print(a)            // [1, 2, 3]
let c = a.copy()
c.push(4)
print(a)            // [1, 2, 3]
```

### 3.3 Variables and constants

```v2
let count = 0          // variable
let nothing            // same as `let nothing = null`
const LIMIT = 10       // cannot be reassigned

count = count + 1
count += 1             // also -=, *=, /=, %=
```

- Variables live in the body (`{ ... }`) of the `if`, loop, `try` or function where they are
  declared. There is no bare `{ ... }` block: a `{` that starts a statement is a dict.
- Declaring the same name twice in the same block is an error; an inner block may *shadow* it.
  A function's parameters, a loop's variables and a `catch` name count as declared in the body they
  belong to, so `func f(x) { let x = 1 }` is an error. In a loop's body, `let i = i + 1` for an `i`
  declared outside the loop is an error too: it would make a new `i` each turn, and the one the
  loop tests would never change. Write `i = i + 1` (or `i += 1`).
- Lists and dicts that point at each other (a parent pointer, a doubly linked list, a list holding
  itself) are not freed on V2's interpreter (a script's first run, and any script with blocks):
  break the link when you are done. A built program (`v2 build`'s, or the one V2 makes for a
  script's later runs) frees them.
- `x += y` always means `x = x + y`. On a list that makes a **new** list, a full copy each time:
  other names for the old list don't see the change, so build long lists with `.push()`, which
  changes a list in place. On a string `+=` is cheap: a string no other name holds grows in place,
  so building a long one with `s += piece` in a loop is fine, and other names keep the old text.
  `s = s + piece` copies the whole string each time.
- `const` stops reassignment of the name. A `const` list can still be changed with `.push()`.
- Assigning to a name that was never declared is an error — there are no accidental globals.
- A name is usable from its `let` on. Until that line runs in a body, the name still means what it
  means outside it, if anything: a variable of an outer scope (a function's `print(x)` before its
  own `let x` reads the file's `x`), or V2's builtin of that name (`len` before a `let len`). Only
  when there is none is reading it a `NameError`, which for a name of the file says where it is
  declared (`'total' is used before its let on line 12`), also from a function called before then.

### 3.4 Operators

From lowest to highest precedence:

| Level | Operators                          | Meaning                                             |
| ----- | ---------------------------------- | --------------------------------------------------- |
| 1     | `c ? a : b`                        | conditional                                         |
| 2     | `a ?? b`                           | `a` unless it is `null`, then `b`                   |
| 3     | `\|\|`                             | or (returns the first truthy operand)               |
| 4     | `&&`                               | and (returns the first falsy operand)               |
| 5     | `==`  `!=`                         | equality                                            |
| 6     | `<` `>` `<=` `>=` `in` `not in`    | comparison, membership                              |
| 7     | `+` `-`                            | add, subtract, concatenate                          |
| 8     | `*` `/` `%`                        | multiply, divide, remainder                         |
| 9     | `-x` `!x`                          | negate, not                                         |
| 10    | `**`                               | power (right-associative: `2 ** 3 ** 2` is `2 ** 9`) |
| 11    | `f(x)` `x[i]` `x[a:b]` `x.y` `x?.y` | call, index, slice, member, null-safe member        |

Rules worth knowing:

- `/` always produces a `float`: `7 / 2` is `3.5`; `div(7, 2)` rounds down to `3` (`7 // 2` would be
  `7` and a comment, so V2 reports a line like that). `%` follows the sign of the divisor: `-7 % 3`
  is `2`. Dividing by zero (with `/`, `%` or `div`) is a `ValueError`, and so is an `int` result
  that doesn't fit in 64 bits.
- `+` joins two strings, two lists or two bytes values. `"a" + 1` is a `TypeError` — use
  `"a${1}"` or `"a" + str(1)`.
- `"ab" * 3` is `"ababab"`; `[0] * 3` is `[0, 0, 0]`.
- `==` compares values deeply (`[1, [2]] == [1, [2]]` is `true`). `1 == 1.0` is `true`. Values of
  different types are simply not equal. Two handles are equal when they point at the same foreign
  object, and two functions or two errors when they are the same one.
- `<`, `>` and friends work on numbers and on strings. Comparing anything else is a `TypeError`.
  Strings compare by Unicode code point, so `"Z" < "a" < "Ä"`: to sort without regard to case,
  use `xs.sort(key: s => s.lower())`.
- Comparisons don't chain: `a < b < c` and `a == b == c` are a `SyntaxError`; write
  `a < b && b < c`.
- `x in list` checks elements, `k in dict` checks keys (`false` when `k` isn't a string),
  `s in str` checks substrings (`s` must be a string), and `x in bytes` checks for a byte value
  (an int) or a sub-sequence (bytes).
- `user?.name` is `null` when `user` is `null`, instead of an error. The rest of the chain is
  skipped too: `user?.address.city` is `null` when `user` is `null`. (A missing dict key is still a
  `KeyError` — `?.` only guards against `null`.)

### 3.5 Strings

```v2
let s1 = "double quotes"
let s2 = 'single quotes'
let path = r"C:\Users\ada\data.csv"      // raw: backslashes are kept as-is
let name = "Ada"
let hello = "Hello, ${name}! 2 + 2 = ${2 + 2}"
let price = "${19.999:.2f}"               // "20.00" — `:.Nf` rounds a number to N decimals (up to 99)
let shown = 'costs ${price}'              // '…' keeps ${…} as text

let poem = """
    Roses are red,
    V2 glues them all.
    """
```

In a triple-quoted string the text starts on the line after the opening `"""`, the closing `"""`
sits on its own line, and its indentation is removed from every line. The result above is
`"Roses are red,\nV2 glues them all."` (no trailing newline). `r"""…"""` works too.

Escapes: `\n` `\t` `\r` `\\` `\"` `\'` `\0` `\$` `\xNN` `\u{1F600}`. Any other escape is a syntax
error (so a typo like `"\d"` is caught instead of silently kept).

A `"…"` or `"""…"""` string fills in each `${expr}` with the value's text; `'…'`, `r"…"` and
`b"…"` strings never do. `\${` writes the text `${`, and a `$` without a `{` is text, as are braces
without a `$` (`"{name}"`, JSON's `"{\"a\": 1}"`). An `f` before the quote is a `SyntaxError`:
`strings fill in ${...} by themselves now: drop the f`. `:.Nf` is the only format: any other is a
`SyntaxError` whose hint says what to write instead, padding with `" " * n` for a width or an
alignment (`${x:>8}`), else the format in a block (`${x:.3e}`: `@py(x) { f"{x:.3e}" }`).

Strings are indexed by character: `"héllo"[1]` is `"é"`, `"hello"[-1]` is `"o"`,
`"hello"[1:3]` is `"el"`, and `len("héllo")` is `5`. A character is a Unicode code point, as in
Python: an emoji with a skin tone is 2, a family emoji 7, and an `é` written as `e` plus an accent
is 2. Strings are compared as written, not normalized (`import { normalize } from
py.unicodedata`, then `normalize("NFC", s)`, makes one form). JavaScript counts differently:
its `.length` and `indexOf` count UTF-16 units, so an index from JavaScript isn't one in V2.
Case and order are the same in every language (`"İ".lower()` is `"i̇"`, and `sort` puts `Ç` after
`z`): for a language's own, use a @js block, as in `names.sort(new Intl.Collator("tr").compare)`
and `s.toLocaleUpperCase("tr")`; numbers and dates its way too, as in
`@js(x) { x.toLocaleString("de-DE", {minimumFractionDigits: 2}) }` (`1.234,50` for `1234.5`).

String methods:

| Method                       | Result                                           |
| ---------------------------- | ------------------------------------------------ |
| `s.upper()`, `s.lower()`     | changed case                                     |
| `s.trim()`                   | without leading/trailing whitespace              |
| `s.split(sep = null)`        | list of parts; without `sep`, split on runs of whitespace with no empty parts: `" a  b ".split()` is `["a", "b"]` |
| `s.lines()`                  | list of lines, split at `\n`, `\r\n` and a lone `\r` (old Mac files) |
| `s.replace(old, new)`        | every `old` replaced                             |
| `s.starts_with(p)`, `s.ends_with(p)` | `bool`                                   |
| `s.index_of(sub)`            | character index of the first match, or `-1`      |
| `s.encode()`                 | UTF-8 `bytes`                                    |

`bytes` has `len(b)`, indexing (gives an `int` 0–255), slicing, `b.decode()` (UTF-8 to `str`) and
`b.hex()`.

### 3.6 Lists and dicts

```v2
let xs = [5, 3, 8]
xs.push(1)                  // [5, 3, 8, 1]
let last = xs.pop()         // 1
xs.sort()                   // sorts in place: [3, 5, 8]
print(xs[0], xs[-1], xs[0:2])   // 3 8 [3, 5]

let user = {name: "Ada", "favorite number": 7}
print(user.name)            // Ada — `d.key` works for simple keys
print(user["favorite number"])
user.email = "ada@example.com"
print("email" in user)      // true
print(user.get("phone", "none"))   // none
```

Dict keys are always strings. In a literal, a bare word (`name:`, also one of V2's own words
such as `from:` or `if:`) is a string key, and after a dot it is a name (`d.from`); write
`[expr]: value` to compute a key. Reading a missing key with `d[k]` or `d.k` is a `KeyError`; use
`d.get(k, default)` when a key may be missing. `len(x)` is the number of items in a list or dict.

| List method              | Effect                                        |
| ------------------------ | --------------------------------------------- |
| `push(...items)`         | add items to the end (`xs.push(...ys)` appends a whole list) |
| `pop(i = -1)`            | remove and return the item at index `i` (default: the last) |
| `insert(i, x)`           | insert at index                               |
| `sort(key = null, reverse = false)` | sort in place, stable; the items (or `key(item)` results) must be all numbers or all strings; `reverse: true` sorts descending |
| `reverse()`              | in place                                      |
| `map(f)` / `filter(f)`   | new list                                      |
| `join(sep)`              | string made of the items                      |
| `index_of(x)`            | index or `-1`                                 |
| `get(i, default = null)` | item at index, or `default` if out of range   |
| `copy()`                 | shallow copy                                  |

| Dict method              | Effect                                        |
| ------------------------ | --------------------------------------------- |
| `keys()` / `values()`    | lists                                         |
| `get(k, default = null)` | value or default                              |
| `remove(k)`              | remove and return the value                   |
| `copy()`                 | shallow copy                                  |

To merge two dicts, copy one and set the other's keys: `let c = a.copy()`, then
`for k, v in b { c[k] = v }` (V2 has no `{...a, ...b}`, `{**a, **b}`, `a | b` or `a + b` for dicts).

If a dict holds a function (or a foreign function you got as a value) under a key, `d.name(args)`
calls it — even when a dict method has the same name. Otherwise `d.name(args)` calls the dict
method.

### 3.7 Control flow

```v2
if score >= 90 {
    print("A")
} elif score >= 75 {
    print("B")
} else {
    print("keep going")
}

while len(queue) > 0 {
    handle(queue.pop())
}

for name in ["ada", "grace"] { print(name) }
for i in 0..3 { print(i) }                 // 0 1 2  (end is excluded)
for i, name in ["ada", "grace"] { print(i, name) }   // index and item
for key, value in {a: 1, b: 2} { print(key, value) }
for ch in "héllo" { print(ch) }            // characters
```

A statement's head may be wrapped in parentheses and never needs them: `if (x > 0) { }`,
`while (x > 0) { }`, `for (i, name in names) { }` and `catch (e) { }` are fine too. Braces are
always required, and the opening `{` goes on the same line as `if`, `while`, `for`, `func`, `try`
and so on. `elif`, `else`, `catch` and `finally` may start a new line. `break` and `continue` work in `while` and `for`. `a..b` is only allowed in a `for`
head; elsewhere use `range(a, b)`, which returns a list. A `for` loop walks over a snapshot of the
list or dict taken when the loop starts, so changing it inside the loop doesn't affect which items
the loop visits. Iterating a handle iterates the foreign object (see
[chapter 9](#9-values-across-the-boundary)).

### 3.8 Functions

```v2
func greet(name, greeting = "Hello") {
    return "${greeting}, ${name}!"
}

print(greet("Ada"))                          // Hello, Ada!
print(greet("Ada", greeting: "Welcome"))     // named argument (any word: df.agg(func: "sum"))

func total(...nums) {                        // collects extra arguments into a list
    let s = 0
    for n in nums { s += n }
    return s
}
print(total(1, 2, 3))                        // 6
print(total(...[4, 5]))                      // spread a list into arguments: 9

let double = x => x * 2                      // an anonymous function
let add = (a, b = 1) => a + b                // parameters as in func: defaults, ...rest
let shout = s => {                           // => { } holds statements
    return s.upper() + "!"
}
```

- `func` followed by a name declares a function. `=>` makes an anonymous one: `x => x * 2` for one
  parameter, `(a, b = 2, ...rest) => a + b` or `() => 1` for any other list. The expression after
  `=>` goes as far as an expression goes: a comma or a closing bracket ends it, as in
  `f(x => x * 2, y)`. A `{` after `=>` always starts statements, so a function that returns a dict
  puts it in parentheses: `x => ({name: x})`. Messages and stack traces name an anonymous function
  after where it was written: `func@main.v2:12`.
- A named `func` can be called before the line where it is declared (declarations are hoisted
  within their block).
- A function without `return` returns `null`.
- Calls are checked: missing arguments, extra arguments and unknown argument names are all an
  `ArityError`.
- `...xs` spreads a list into positional arguments; there is no `**` or dict spread for named
  arguments. Name them in the call, or, for a dict of them, call the function in a block:
  `@py(f, opts) { f(**opts) }`.
- Functions are values: pass them around, store them in lists and dicts, return them.
- Closures capture variables, not copies. Each loop iteration gets its own variable, so
  `() => i` made inside `for i in 0..3` remembers that iteration's `i`.
- Deep recursion stops with a `RecursionError` instead of crashing.

### 3.9 Errors

```v2
func parse_port(text) {
    let port = int(text)                     // throws ValueError if text is not a number
    if port < 1 || port > 65535 {
        throw error("ValueError", "port out of range: ${port}")
    }
    return port
}

try {
    parse_port("99999")
} catch e {
    print(e.type, "-", e.message)            // ValueError - port out of range: 99999
    print("at ${e.file}:${e.line}")
} finally {
    print("done")
}
```

- `error(type, message, data = null)` makes an error value; `throw` raises it. `throw "text"` is
  shorthand for `throw error("Error", "text")`.
- `catch e` binds the error; `catch { }` without a name is allowed. Rethrow with `throw e`.
- Every error carries its location and a stack, so you always know **where** it happened.

| Field          | Meaning                                                           |
| -------------- | ----------------------------------------------------------------- |
| `e.type`       | kind, e.g. `"ValueError"`, `"KeyError"`, `"ForeignError"`         |
| `e.message`    | human-readable text                                               |
| `e.file`, `e.line`, `e.col` | where it was raised                                  |
| `e.trace`      | list of stack frames as strings, innermost first                  |
| `e.data`       | optional extra value; for a foreign exception, a dict of its own simple fields (Node's `code`, as `"ENOENT"`; an `OSError`'s `errno` and `filename`; the `n` of `sys.exit(n)` or `process.exit(n)` in a block, as `exit_code`), or `null` |
| `e.lang`       | `null` for V2 errors, or the language tag (`"py"`, `"js"`, …)     |
| `e.foreign_type` | the foreign exception class, e.g. `"ZeroDivisionError"`         |
| `e.cause`      | the error this one was raised from (a foreign exception's cause, e.g. Python `raise … from …`, JS `cause`), or `null`; `error()` can't set it |
| `e.hint`       | what to do about it, when V2 knows (what an uncaught one prints after `hint:`), or `null` |

Built-in error types: `Error`, `TypeError`, `ValueError`, `KeyError`, `IndexError`, `NameError`,
`ArityError`, `IOError`, `RecursionError`, `ImportError`, `AssertionError`, plus the language
errors in [chapter 10](#10-errors-across-the-boundary).

A mistake in the code itself (a missing `}`, a misspelled keyword, declaring a name twice) is a
`SyntaxError`. It is reported **before anything runs**, so it can't be caught by `try` in the same
file; in a file you `import`, it becomes an `ImportError` in the importing file.

An uncaught error prints like this and exits with code 1 (3 for a `LangNotFoundError`):

```text
main.v2:4:9: ValueError: port out of range: 99999
    throw error("ValueError", "port out of range: ${port}")
    ^
  at parse_port (main.v2:4)
  at main.v2:10
```

The location is where the error was first thrown; rethrowing with `throw e` keeps it. The report
starts on a line of its own, also after `print("x", end: "")` and a C or C++ block's `printf`
without a newline. Control characters and the bidi characters that reorder text on screen
(U+202A to U+202E, U+2066 to U+2069) in a file's name print escaped there and in every message
(`\n`, `\u{1b}`, `\u{202e}`), as `e.file` holds it, so a name can't split a line, act on the
terminal or show reversed. The report shows the rest of its text the same way (a key or a value
the message quotes from data, the hint, a `caused by:` line), except that a message's line breaks
and tabs stay; `e.message` keeps the text as it is. In the source line under the header, a bidi
character prints as `\u{202e}` too.

### 3.10 Modules

```v2
// util.v2
func slug(text) {
    return text.lower().replace(" ", "-")
}
let _cache = {}          // names starting with `_` stay private
```

```v2
// main.v2
import "./util.v2" as util
print(util.slug("Hello World"))    // hello-world
```

- Paths are relative to the importing file and end in `.v2`. Another kind of file (`data.csv`,
  `helper.py`) is an `ImportError` that says how to use it instead. So is a pipe or a device
  (`cannot import './m.v2': it is a pipe or a device, not a file`, also for a link to
  `/dev/zero` and for `/dev/stdin` from a pipe), and a link that leads nowhere or in a loop (the
  file, or a folder on the way) says that and what fixes it, in a run and in `v2 check`; a file V2
  may not read gives the system's reason (`Permission denied`). A missing module's error names the
  file of its folder you probably meant (`did you mean './Util.v2'?`, for the wrong case too), or a
  file or a folder on the way whose name looks the same but is written in decomposed Unicode, as
  macOS writes names.
- A module runs once, the first time it is imported; later imports reuse it, also when they reach
  it by another path (through a link, say).
- `util` is a dict of the module's exported names, taken when the module finishes running.
  Reassigning a module variable later does not change what importers see — export a function
  if you need the current value.
- Every top-level name not starting with `_` is exported — including functions a module imported
  from other languages, so a module can wrap foreign code for the rest of your program.
- Circular imports are an `ImportError` that shows the cycle.

### 3.11 Builtins

The host has only these built-in functions. Dates, HTTP, regex, math beyond these and anything
bigger come from the languages you embed. The old names `json_parse`, `json_stringify`, `to_v2`,
`getenv`, `engine_available` and `define_engine` are a `NameError` whose message names the new
one (`from_json`, `to_json`, `to_data`, `env`, `has_lang`, the `lang` statement of
[13.3](#133-declaring-a-language-in-the-script)).

| Function                                | Does                                                        |
| --------------------------------------- | ----------------------------------------------------------- |
| `print(...values, sep: " ", end: "\n", stderr: false)` | print values separated by `sep`, followed by `end`; `stderr: true` writes to standard error |
| `input(prompt = "", echo: true)`        | read one line from standard input (without the newline); `null` at end of input. For a password, `echo: false`: when standard input is a terminal, what is typed isn't shown until the line ends (or Ctrl+C stops the program; while Ctrl+Z has stopped it, the shell shows typing as usual, and `fg` hides it again), and V2 prints the line break the Enter didn't show; a V2 in the background (`v2 x.v2 &`) asks once `fg` brings it to the foreground; from a pipe or a file it reads as usual |
| `len(x)`                                | length of a str, bytes, list, dict or handle                |
| `type(x)`                               | type name as a string                                       |
| `str(x)`, `int(x)`, `float(x)`, `bool(x)` | conversions (`int("42")`, `str(3.5)`, …); `int` and `float` read the digits 0–9 and a sign, without `_`, spaces or thousands separators (spaces around the number are ignored; `float` also reads a point, an exponent, `1e3`, and `inf` and `nan`; `int("3.0")` is a `ValueError`) |
| `range(end)`, `range(start, end, step = 1)` | list of ints; positional arguments only                 |
| `min(...values)`, `max(...values)`      | smallest / largest of the arguments, or of a list's items when the only argument is a list (`max(xs)`); all numbers or all strings; on a tie the first wins; no values is a `ValueError` |
| `sum(xs)`                               | sum of a list of numbers: a float if any item is one; `sum([])` is `0` |
| `abs(x)`                                | absolute value of an int or float                           |
| `round(x, digits = 0)`                  | `x` rounded to `digits` decimals, ties to even, exactly as `"${x:.Nf}"` prints it: `round(2.5)` is `2`, `round(2.675, 2)` is `2.67`. `digits` 0 gives an int, so NaN, infinity and floats beyond the 64-bit range (about ±9.22e18) are a `ValueError`; more gives a float, for any float (`round(1e300, 1)` is `1e300`); fewer is a `ValueError`; an int `x` comes back unchanged |
| `div(a, b)`                             | integer division of two ints, rounded down: `div(-7, 2)` is `-4`, and `div(a, b) * b + a % b == a` (V2 has no `//`: it starts a comment) |
| `from_json(text)`, `to_json(value, indent = null)` | JSON in and out, nested 1,000 levels deep at most (deeper is a `ValueError`); `from_json` skips one leading byte-order mark, as `read_file` does, and JSON has no NaN or infinity, so `to_json` of one is a `TypeError` (its hint: store `null` instead) |
| `read_file(path, binary: false)`        | file contents as `str`, without a leading byte-order mark (or `bytes` with `binary: true`); `f.txt/`, a separator after a file's name, is refused; a file that isn't UTF-8 is an `IOError` whose hint says how to read it (one that is UTF-8 up to a character cut at its end, as a log still being written is, says so where V2 can tell); one that holds more than 1 GiB (`/dev/zero` too) is an `IOError` that says to read it in pieces in a block, as its hint shows (its first MiB, and for a file its last) |
| `write_file(path, data, append: false)` | write a `str` or `bytes`, replacing the file; `append: true` adds to its end (creating it if missing); `f.txt/` is refused, as in `read_file` (for a file another program reads, below) |
| `exists(path)`                          | `true` if a file or folder is there (a path that ends in a separator, `x/`, asks for a folder; `false` on any error; a path that starts with `~` or `$HOME` is refused, below) |
| `list_dir(path)`                        | list of the names in a folder, sorted by code point as `sort()` sorts strings (`LC_ALL=C ls`'s order, not your locale's); one name that isn't UTF-8 fails the whole call, an `IOError` (rename that file, or list the names as bytes with `os.listdir` in a `@py` block, as its hint shows) |
| `make_dir(path)`                        | create a folder and any missing parents; an existing folder is fine |
| `remove_file(path)`                     | delete a file (not a folder), a read-only one too, as `rm` does: a link goes, not what it points to (a link to a folder too, one that leads nowhere too; `link/` names the folder; `f.txt/` is refused, as in `read_file`) |
| `script_dir()`                          | absolute path of the folder of the `.v2` file containing the call |
| `exec(argv, input = null)`              | run a program without a shell (below)                       |
| `parallel(items, f, workers: null)`     | `f(item)` for each item of a list, on all the computer's cores at once: the list of results, in the items' order (below) |
| `env(name, default = null)`             | environment variable                                        |
| `args()`                                | command-line arguments after the script name                |
| `sleep(seconds)`                        | wait (an int or float ≥ 0); Ctrl+C still stops the program  |
| `time()`                                | seconds since 1970-01-01 UTC, as a float                    |
| `exit(code = 0)`                        | stop the program now; workers are shut down cleanly (their exit handlers run, and Python's open files are flushed; a JavaScript stream's writes still pending in a call from JavaScript are lost, as with `process.exit()`), but `finally` blocks don't run; `code` is a 32-bit signed int (else a `ValueError`); a shell sees only 0-255 (`exit(256)` reads as 0), so use 0-255 for a code a shell checks |
| `error(type, message, data = null)`     | make an error value                                         |
| `assert(cond, message = "assertion failed")` | throw `error("AssertionError", message)` if `cond` is falsy |
| `to_data(h)`                            | convert a foreign handle to plain V2 data ([9.2](#92-handles-everything-else)) |
| `has_lang(name)`                        | `true` if that language's toolchain was found (`false` for unknown tags); never starts it |

Relative paths in the file functions and in `exec` are relative to the folder you run `v2` from (the
working directory), like in Python and Node. For a file next to your script, use `script_dir()`:
`read_file("${script_dir()}/data.csv")`. `import` paths and `extern` library paths are relative to
the `.v2` file instead. A block that changes its working directory (`os.chdir`, `process.chdir`)
changes it for its own language only: V2's file functions and `exec` keep V2's. A function that a
compiled block exports, or an `extern` function, runs inside V2's process, so its `chdir` changes
V2's too. Paths go through symbolic links: `script_dir()` is the real folder of the script, where
the search for `v2.toml` starts too. A link on the way that leads nowhere or in a loop is named in
the error, with what fixes it. `write_file` replaces a file's contents in place, not all at once:
for a file another program reads, write a new file and rename it over the old one (`os.replace` in a
`@py` block). `write_file("/dev/stdout", data)` (and `/dev/stderr`, `/dev/fd/1`, `/dev/fd/2`) writes
through V2's own stream, after what `print` wrote, and `read_file("/dev/stdin")` reads the rest of
standard input, after what `input()` read. The file functions raise `IOError` when they fail
(`exists` just returns `false`); a write to a read-only file says how to make it writable
(`chmod u+w`). Paths are taken as written: `/` alone separates their parts (a backslash is part of a
name), and `~` and `$HOME` are a shell's, so a path whose first part is one is an `IOError` in every
file function, `exists` too (`cannot read '~/notes.txt': V2 doesn't expand ~ in paths`, `./~` for a
folder really named so), and so is another user's home folder, `~root/x`, when there is such a user
(Word's `~WRL0001.tmp` is just a name): build such a path with `env` (the error's hint says so). An
empty path is an `IOError` too (`exists("")` is `false`). `env` and `args()` turn invalid UTF-8 into
U+FFFD instead of failing.

`exec` runs a program directly, without a shell, so its arguments reach it exactly as given:

```v2
let r = exec(["git", "log", "-1", "--format=%s"])
if r.code == 0 { print(r.stdout.trim()) } else { print(r.stderr, stderr: true) }
```

`argv` is a non-empty list of strings, each one argument as written; a program name without a
path separator is searched on `PATH` like language commands, never in the current folder: a program
there is run by its path, `exec(["./build.sh"])`. A script runs through its program:
`exec(["python3", "tool.py"])`. A `str` or `bytes` `input` becomes the program's standard input
(with `null` it is empty). The program runs in V2's working directory and environment (plus
`PYTHONIOENCODING=utf-8` when that isn't set, so a Python program writes UTF-8, which V2 reads),
with no timeout. The result is a dict `{code, stdout, stderr}`, both outputs captured
whole (up to 1 GiB each: past that, as for `exec(["yes"])`, the program is stopped and `exec`
raises `IOError`) and decoded as UTF-8 (invalid bytes become U+FFFD; UTF-16 output with a byte
order mark is read as UTF-16). A non-zero `code` is not an error; a program killed by a signal
has `code` 128 + the signal number. A program that can't start raises
`IOError: exec: cannot start 'gitt': <reason>` (`there is no such file` for a path that isn't
there), and one whose arguments are too long for the system (`Argument list too long`) gets a
hint: pass the data as input, in a file, or a part at a time.
`exec` returns when the program exits, and what the
program started is stopped then, or on Ctrl+C; only a process that escapes that
([chapter 16](#16-security-and-trust)) and keeps the outputs open makes `exec` wait until it closes
them.

`parallel(items, f)` calls `f` on the items of a list at the same time, one copy of the program
per core, and gives the list of what it returned, in the items' order:

```v2
func steps(n) {
    let count = 0
    while n != 1 {
        n = n % 2 == 0 ? div(n, 2) : 3 * n + 1
        count += 1
    }
    return count
}
print(parallel([27, 97, 871], steps))     // [111, 118, 178]
```

It does what a loop calling `f` on each item in turn would: the same results, the same output in
the same order, the same error. Only the time differs, and one thing more: each copy is the
program as it was at the call (Linux's `fork`, so nothing is copied until it changes), so `f`
sees every variable and function, but what it changes in them stays in its copy: the caller
never sees it, and a later item may or may not (a copy runs several items, one after another,
and which ones is up to chance), so return what you need rather than keep it in a variable. A
module that first runs inside `f` (at its first `import`) runs once in each copy that imports it:
import it before `parallel` to run it once. Files `f` writes are real files. `workers`
says how many copies (an int, at least 1); by default one per core, and never more than there
are items. Each copy takes the next item no copy has taken yet, so long items and short ones
share out.

- What `f` prints waits until the items before it are done, then shows, item by item (each
  item's stdout, then its stderr; as printed when they are one terminal, pipe or file).
- What `f` returns comes back as a copy: it must be data, `null`, bools, numbers, strings,
  bytes, lists, dicts and errors, nested 1,000 levels at most (deeper, or a list that holds
  itself, is a `ValueError`); a function or a handle is a `TypeError`. A list that appears twice
  comes back as two lists.
- An error from `f` (or an `exit()`) ends `parallel` as it ends the loop: the first item, in the
  items' order, whose call fails decides it, after what the items before it printed. Copies busy
  with later items are stopped and what they printed is dropped, but what they did to files
  stays done. A copy that dies (killed, out of memory) is an `Error` naming its item.
- A copy reads no standard input (`input()` gives `null`), and it can't run a block or call into a
  language that runs in a process of its own (a function or handle from Python, JavaScript,
  TypeScript or Lua): that's an `Error` in the copy, so do that part before or after `parallel`.
  `extern` functions work there, and so do the functions of a `@c`, `@cpp`, `@rust` or `@zig` block
  once one of them was called before `parallel`. A `@go` function doesn't (an `Error` too): Go's own
  threads aren't copied.
- A `parallel` inside `f` makes copies of its own. Ctrl+C stops them all.
- A copy takes about a millisecond to start (more for a program holding a lot of memory), so
  `parallel` pays off when each item takes a millisecond or more: give it a list of slices, not a
  million tiny items.

---

## 4. Embedded blocks

An **embedded block** is a piece of another language written directly in a `.v2` file.

```v2
@py {
    import platform
    print("Python running on", platform.system())
}
```

### 4.1 Syntax

```text
@tag [label] [(args)] { foreign code }
```

- `tag` picks the language: `py`, `js`, `ts`, `lua`, `c`, `cpp`, `rust`, `zig`, `go`, a run language
  such as `ruby` (see [chapter 5](#5-languages)), or a custom language ([chapter
  13](#13-custom-languages)).
- `label` is an optional name, so other code can import from this block: `@py stats { ... }`.
- `(args)` passes V2 values into the block (see 4.4).
- The opening `{` must be on the **same line** as the end of the header (a long args list may wrap
  across lines; the `{` goes after its closing `)`). In a block that spans several lines, nothing
  but whitespace may follow that `{`: the code starts on the next line.

Your code is handed to the other language **as written**. V2 only removes the common indentation
of the code lines (so you can indent blocks to match the surrounding V2 code; a line holding only a
comment doesn't count, lines of a multi-line string lose it only where they have it, and mixing
tabs and spaces in that indentation is an error) and blanks out its own `@export`/`@import` lines, keeping line numbers
intact. V2 never pastes V2 values into foreign code. The only code V2 ever adds is the small
wrappers it generates around compiled blocks (chapter 11).

### 4.2 Braces inside foreign code

For `py`, `js`, `ts`, `lua`, `c`, `cpp`, `rust`, `zig` and `go` blocks, V2 finds the closing `}`
while understanding that language's strings and comments, so code like `print("}")` or
`char c = '{';` is fine. For run languages and custom languages (chapter 13) V2 simply counts
braces.

Two rules catch mismatched braces early:

- In a block that spans several lines, the closing `}` must be the first thing on its line.
- After the closing `}` of **any** block, even a one-line one, only `)`, `]`, `}`, `,`, `;` or a
  comment may follow on that line.

If a block contains braces V2 cannot match — for example a C `#define`, a heredoc, an unusual
string form, or a JavaScript regex right after `)` — use the **fence form**: three or more backticks
after the header, closed by a line holding only the same backticks.

````v2
@js report ```
    const opener = /\{+/;
    function render(x) { return String(x).replace(opener, "("); }
    @export { render }
```
````

The closing fence stands alone on its line, also when the block is part of an expression: what
follows the block (a `)`, a `,`) goes on the line after it.

````v2
print(@js ```
    "a{{b".replace(/\{+/, "(")
```
)
````

An unterminated block is a syntax error that points at the line where the block started.

### 4.3 Action blocks and definition blocks

There are two kinds of block, decided by whether the block contains `@export`:

| Kind                 | Contains `@export`? | Runs                                  | Keeps its state? |
| -------------------- | ------------------- | ------------------------------------- | ---------------- |
| **Action block**     | no                  | every time the program reaches it     | no — fresh each run |
| **Definition block** | yes                 | once ([when it runs](#when-a-language-starts)) | yes — functions and globals live on |

```v2
for i in 0..3 {
    @py(i) { print("action run", i) }     // runs three times
}

@py counter {
    count = 0
    def bump():
        global count
        count += 1
        return count
    @export { bump }
}
import { bump } from counter
bump()
print(bump())    // 2 — the definition block's state persists
```

Blocks run **in program order**, like any other statement, with one exception: a language nothing
needs yet doesn't start just because V2 passed one of its definition blocks (see
[When a language starts](#when-a-language-starts)). In V2 code, an `import` must come after the
block it imports from; otherwise V2 reports which block is missing. (`@import` *inside* a block
looks the function up when it is called, so blocks can import from each other in any order — see
chapter 8.)

If a definition block fails while loading (say, a Python exception in its top-level code), it
stays failed: the first reach raises that error, and reaching it again raises
`ImportError: block 'stats' failed to load: <the original error>` instead of running its code a
second time.
Block args of a definition block are evaluated once, when it loads.

Each block has its **own namespace**: a variable defined in one `@py` block is not visible in
another. Blocks of the same language do share one worker process, so a library imported in one
block loads fast in the next. To use one block's functions in another block, `@export` and
`@import` them (see [chapter 8](#8-cross-language-calls-and-callbacks)).

### 4.4 Passing values in: block args

```v2
let nums = [4, 8, 15, 16, 23, 42]
@py(nums, label: "lucky numbers") {
    print(label, "->", sum(nums))
}
```

- `@py(nums)` makes a foreign variable `nums` holding a copy of V2's `nums`.
- `@py(label: expr)` names the foreign variable explicitly and can pass any expression.
- The name must be one the block's code can use. A keyword (`class`), a name Python keeps for
  itself (`__name__`) or JavaScript's `undefined` or `yield` is a `ValueError` whose message names
  one that works (`@py(class_: …)`); so is a name Python reads as another (`ﬁle`, with the
  ligature, is `file` to Python: `@py(file: ﬁle)`), with the code points of the first character
  that changes, since the micro sign `µ` (U+00B5) and Python's `μ` (U+03BC) look the same.
- Args work for `py`, `js`, `ts` and `lua` blocks, run languages and custom languages. Compiled
  blocks take their inputs through exported functions instead (chapter 11); `@c(x) { }` is a
  `SyntaxError`.

Values are **passed as data, never pasted into source code**, so there is no quoting or
injection problem.

### 4.5 Getting values out: blocks as expressions

An action block can be used as an expression. Its value is:

- for `py`: the value of the **last expression** in the block,
- for `js`, `ts`: JavaScript's **completion value** — what `eval` of the block would return
  (`undefined` becomes `null`),
- for `lua`: the block read as an **expression**, else what it **returns** ([Lua](#lua--lua)),
- for compiled languages and `run` languages (built-in or custom): the program's **standard
  output** as a `str` (invalid UTF-8 becomes U+FFFD), with one trailing newline removed.

When a compiled or `run` block is used as a plain statement instead, its output is printed
normally, in order.

```v2
let data = [3, 1, 2]
let avg = @py(data) { sum(data) / len(data) }            // 2.0
let upper = @js(name: "ada") { name.toUpperCase() }      // "ADA"
let when = @py {
    import datetime
    datetime.date.today()                                # a handle — see chapter 9
}
print(when.year)
```

In a `py` block, if the last statement is not an expression (an assignment, `def`, `import`), the
block's value is `null`. If it is a compound statement (`with`, `for`, `if`, `try`, `while`,
`match`), whose last line may look like the value but is inside it, using the block's value is a
`ForeignError` (`foreign_type` `"SyntaxError"`) that says to put the value on a last line of its
own. Definition blocks are statements only; using one as an expression is a syntax error.

At the start of its code JavaScript reads `{` as a block of code, so a `js` block whose value is
an object is written `@js { ({a: 1}) }`: `@js { {a: 1} }` used as a value is an error saying so.
In a block of several lines, end a line with `;` when the next one starts with `(`, `[` or a
backtick: JavaScript would read the two as one (`1` then `({a: 1})` is the call `1({a: 1})`). A
block whose value is used and whose last line would be read so is an error saying this.

A block value used as an operand, or followed by `.method()`, must be in parentheses:
`(@py { 1 }) + 2`, `(@py { "ada" }).upper()`.

### 4.6 Output and input

Output from blocks (`print` in Python, `console.log` in JavaScript, `printf` in C, …) goes to the
same place as V2's `print`, **in program order** — even when output is redirected to a file.

One exception: output written *below* the language level — by a Python C extension or a Lua C
module, `os.write(1, …)`, `os.system` (Lua's `os.execute`), or a child process a block starts —
goes to standard error instead, so it can't mix into V2's internal communication with the worker. It isn't ordered
with the block's own prints: it can come before them. In JavaScript, `fs.writeSync(1, …)` is the
block's standard output, as `process.stdout.write` is.

Blocks see where V2's output goes. In Python, `sys.stdout.isatty()` and `os.isatty(1)` say
whether V2's standard output is a terminal (`sys.stderr.isatty()` and `os.isatty(2)` its standard
error), and `shutil.get_terminal_size()` gives the terminal's size; in JavaScript,
`process.stdout.isTTY`, `columns`, `rows` and `tty.isatty(1)` do, with a terminal's `clearLine`,
`cursorTo`, `moveCursor` and `getColorDepth`. So colors and live progress bars (rich, tqdm, chalk,
ora, cli-progress) show on a terminal and stay out of a file with `v2 x.v2 > out.txt`, with no
`FORCE_COLOR`; with `2> err.log`, what draws on standard output (rich, chalk, cli-progress) stays
on the screen, while tqdm and ora draw on standard error.
The size is the terminal's when the language started: a resize isn't seen. A program that ends
during a live display (Ctrl+C, `exit(n)`, an error) gets its cursor back.

Blocks cannot read standard input: V2's `input()` owns it. Read input in V2 and pass it in as a
block arg. Terminal prompts in blocks (git, ssh, sudo, `getpass`) fail at once.

### 4.7 Labels

Labels are identifiers and must be unique within a file across all languages. Aliases of a tag
mean the same thing: `@python stats` and `@py stats` are the same block kind.

### Errors

| Situation                                         | Error                                   |
| ------------------------------------------------- | --------------------------------------- |
| `{` on the line after the tag                     | `SyntaxError` with a hint               |
| code after the `{` of a multi-line block          | `SyntaxError` with a hint               |
| block never closed, or closing `}` mid-line       | `SyntaxError` at the opening line, suggesting the fence form (or, for a `}` that ends its line, a line of its own for it) |
| args on a compiled block (`@c(x) { }`)            | `SyntaxError`                           |
| two blocks with the same label                    | `SyntaxError`                           |
| unknown tag, e.g. `@pyhton`                       | `UnknownLangError` (did you mean `py`?) |
| language not installed or too old                 | `LangNotFoundError`, saying how to fix it |
| foreign syntax error in a py/js/ts/lua block      | `ForeignError` pointing at the `.v2` line |
| compile error in a c/cpp/rust/zig/go block        | `BuildError` pointing at the `.v2` line |
| reaching a definition block that failed to load   | `ImportError: block 'stats' failed to load: <the original error>` |

---

## 5. Languages

Each block's tag names a **language**. V2 ships nine built-in languages that share functions
with `@export` / `import`, plus the [built-in run languages](#built-in-run-languages) below;
[chapter 13](#13-custom-languages) adds your own.

| Tag (aliases)          | Language   | Needs                                  | Kind        |
| ---------------------- | ---------- | -------------------------------------- | ----------- |
| `py` (`python`)        | Python     | Python 3.10+                           | interpreted |
| `js` (`javascript`)    | JavaScript | Node.js 22.13+ (not 23.0 or 23.1)      | interpreted |
| `ts` (`typescript`)    | TypeScript | Node.js 22.13+ (not 23.0 or 23.1)      | interpreted |
| `lua`                  | Lua        | Lua 5.4+                               | interpreted |
| `c`                    | C          | gcc 7+ or clang 5+                     | compiled    |
| `cpp` (`cxx`)          | C++        | g++ 7+ or clang++ 5+                   | compiled    |
| `rust` (`rs`)          | Rust       | rustc 1.56+ (stable)                   | compiled    |
| `zig`                  | Zig        | Zig 0.14+                              | compiled    |
| `go`                   | Go         | Go 1.21+                               | compiled    |

Interpreted languages run in a **worker process** that starts the first time your program needs that
language and stays until your program ends, so everything in it survives. Compiled languages build a
native library (a program, for a block without `@export`:
[11.4](#114-compiled-action-blocks-run-a-program)) the first time a block is needed, cache it, and
call the library directly inside the V2 process.

### When a language starts

A language costs nothing until your program needs it: when an action block runs, or when a function
imported from it is called. A script with Python, JavaScript and Rust blocks that only calls the
Python ones never starts Node or a compiler.

While a language isn't running, its definition blocks and `import`s at the top level of a file wait
in line. When the language starts, the line runs first, in order, and from then on everything runs
in program order as usual.

```v2
// Python has not started, so this block waits, and so does the import.
@py stats {
    def spread(xs):
        return max(xs) - min(xs)
    @export { spread }
}
import { spread } from stats

print("hello")                   // still no Python
print(spread([1, 2]))            // Python starts, the line runs, then the call
```

Only what can't show the difference waits. These run when reached, as usual: a definition block
with args, one that imports from `v2`, and blocks and imports inside `if`, `try`, loops or functions.
An `import` waits only if the file just calls the name (for a whole-module import, just uses
`m.name`). Read the name as a value (a constant, `print(x)`, passing it to a function) and the
`import` runs at its own line, starting the language. In a V2 module, public names don't wait
either, because other files can use them.

What this means for you:

- **A definition block's top-level effects can come later than its position, or never**, if its
  language isn't needed: its output, files it writes, anything other code would see. Do that work in
  an action block, which always runs when reached.
- An error from something that waited (a missing package, a failing block) appears when the
  language starts or at the first call, not at its own line. The rest of the line still runs first.


### Python — `@py`

- Found as `python3` or `python`, whichever comes first on `PATH` (so an activated virtual
  environment wins). Override with `[lang.py] program`.
- If `[python] venv` is set, that virtual environment's Python and packages are used
  ([14](#14-project-file-v2toml)). A conda environment isn't one: run `v2` where it is activated,
  or name its `python` in `[lang.py] program`. A `conda run` command there needs
  `--no-capture-output` after `run`, as V2 talks to Python over its input and output; without it
  doctor shows py `broken`, and its note and the error say so.
- PyPy, a Python with a JIT compiler, runs `@py` blocks too: `[lang.py] program = "pypy3"`,
  or `V2_LANG_PY=pypy3` for one run. On my machine, plain Python code ran 4–5x faster on PyPy
  8.1 than on CPython 3.14 (loops, dicts, recursion, objects; 1.3x on string work), a call between
  V2 and Python took the same time (about 11 µs), and starting took about 0.1 s longer. PyPy frees
  an object at its next garbage collection, not when the last reference to it goes, so a
  `__del__` runs later, and at exit maybe not at all. Packages written in C, such as numpy, may
  run slower on PyPy or have no build for it: check yours first. PyPy's own error messages and
  tracebacks read differently.
- Where Python modules are found: [chapter 7](#7-importing-foreign-packages).
- Named arguments become Python keyword arguments: `plot(xs, color: "red")`.
- If a Python function returns a coroutine, V2 waits for it (see [8.4](#84-rules) for the one
  exception).
- Output is UTF-8: blocks run in Python's UTF-8 mode, so `open()` also reads
  and writes UTF-8 unless given an encoding (an Excel CSV file: the code page of the Windows that saved it,
  `encoding="cp1252"` for Western European text, `cp1254` Turkish, `cp1256` Arabic; Excel's Unicode
  Text and PowerShell's `Out-File` write UTF-16, `encoding="utf-16"`: the error's hint says which), and Python
  programs a block starts run in it too.
- The value of a block is its last expression, like in a Jupyter cell
  ([4.5](#45-getting-values-out-blocks-as-expressions)).
- On Python 3.10 an error's column (`e.col`, the caret) is the start of its line: 3.10 doesn't
  report columns, 3.11 and later do.
- `sys.exit()` inside Python raises a `ForeignError` (with `foreign_type` `"SystemExit"` and the
  message `sys.exit(3) can't end V2's Python worker; raise an error instead, or end the program
  with V2's exit(3)`) instead of ending
  your program; V2's own `exit(3)` ends it. In blocks, `__name__` is not `"__main__"`, so a
  block whose top level has `if __name__ == "__main__":` is an error at that line: call `main()`
  directly.
- `multiprocessing` workers that are started rather than forked (the default from Python 3.14)
  can't load functions and classes defined in `@py` blocks: each
  says why, and a `Pool` using them never finishes. Put them in a `.py` file next to the `.v2` file
  and import them from there. A block's module is named for its place in the run, so a pickle of
  an object whose class a block defined loads only in that run.

### JavaScript — `@js`

- Found as `node`. Override with `[lang.js] program`.
- Blocks run as scripts with `require` available; `import` *statements* are not allowed inside
  blocks — use `require(...)`, `await import(...)` in an exported async function, or
  `@import { x } from js.package` ([chapter 7](#7-importing-foreign-packages)).
- `require` finds packages the way Node does ([chapter 7](#7-importing-foreign-packages)).
- If a function returns a Promise, V2 waits for it.
- JavaScript has no keyword arguments: calling a JS function with named arguments is an
  `ArityError`.
- A JS function is called with `new` when it is a `class`, or an old-style constructor whose
  `prototype` has its own properties besides `constructor` (like Node's `EventEmitter`); other
  functions are called plainly.
- `process.exit()` inside a block throws an error instead of stopping its worker.
- Each block runs in its own JavaScript realm, so values that come from packages or from V2 may
  fail `instanceof Array` / `instanceof Error`; use `Array.isArray(x)` and check `e.name` /
  `e.message`.

### TypeScript — `@ts`

- Runs on the same Node worker as `@js`, with the types stripped first by Node's built-in type
  stripping. Settings go in `[lang.js]`; `ts` has none of its own.
- Types are **not checked** — run `tsc` yourself if you want checking.
- Stripping only removes type syntax. `enum`, a `namespace` with values (on an older Node, such
  as 22.13, any `namespace`), constructor parameter properties (`constructor(private x: T)`),
  `import x = require(…)`, `export =` and `<T>x` casts are code, and raise a `ForeignError`
  (`ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX`, on early Node 22 releases `ERR_INVALID_TYPESCRIPT_SYNTAX`)
  whose hint says what to write instead (a const object for an `enum`, `x as T` for a cast,
  `const x = require("…")` in a `.cts` file and `import x from "…"` in an `.mts` one), in a block
  and in a `.ts` file alike; or use `@js`. Node 24 refuses `module M { … }` for its keyword: write
  `namespace M`, which takes types only (one with values is code, as above).
- Node doesn't read `tsconfig.json`: to it a `"paths"` alias (`@/lib`, `~/utils`) is a package
  that isn't installed, and the error's hint says so, for an `import`, a `.ts` file's import and
  a block's `require()` or `import()` alike. Import by a relative path, or name the alias in
  `package.json` `"imports"` (`"#lib/*": "./lib/*"`).
- `@js` and `@ts` blocks can import from each other directly.

### Lua — `@lua`

```v2
@lua shapes {
    Point = {}
    Point.__index = Point
    function Point.new(x, y) return setmetatable({x = x, y = y}, Point) end
    function Point:dist() return math.sqrt(self.x ^ 2 + self.y ^ 2) end
    function words(s) return s:gmatch("%a+") end
    @export { Point, words }
}
import { Point, words } from shapes

let p = Point.new(3, 4)                  // a handle to the Lua object
print(p.x, p.dist())                     // 3 5.0: dist is written with :, so p is its self
p.x = 6
print(@lua(p) { p.x + p.y })             // 10
for w in words("one two") { print(w) }   // a Lua iterator, called until it returns nil
print(@lua(xs: [1, 2, 3]) { #xs })       // 3
```

- Found as `lua5.5`, `lua5.4` or `lua`, whichever comes first on `PATH` (Debian and Ubuntu name
  it `lua5.4`); it needs Lua 5.4 or later, and an older one is passed over (`v2 doctor` says
  why). Override with `[lang.lua] program`: the program and its options (`["lua", "-W"]`),
  as V2 adds its own adapter file.
- A block's value is its code read as an expression, as Lua's own prompt reads it
  (`@lua { 1 + 2 }`), else what the block returns (`@lua { local t = {} … return t }`).
- Block args and the names a block imports are variables of the block. Each block has globals of
  its own, over Lua's (`print`, `string`, …): a definition block's stay for its functions, and an
  action block starts afresh each time it runs. `@export` names globals of the block, not `local`s.
- `nil` is `null`; inside lists and dicts it is `V2.null`, as a Lua table can't hold `nil`.
  Integers and floats keep their kind (`1.0` stays a float). A string that isn't UTF-8 is a
  `ConvertError`: for bytes, wrap it, `V2.bytes(s)`. A table whose keys are 1..n is a list, one
  whose keys are strings a dict (its keys sorted: a Lua table has no order), `{}` an empty list
  (`V2.dict()` is an empty dict).
- Functions, coroutines, userdata, tables with a metatable (objects), tables holding functions by
  name (modules, objects) and tables with any other keys (`{1, 2, x = 3}`, `{[1] = 1, [3] = 3}`)
  come back as [handles](#92-handles-everything-else): `h.x` and `h[k]` index as Lua does (a Lua
  list's first item is `h[1]`), `len(h)` is `#h`, `str(h)` is `tostring(h)`. `h.m(a)` is Lua's
  `h:m(a)` when `m` is written with `:` (its first parameter is `self`) or `h` is userdata, else
  `h.m(a)`. `for x in h` gives a list's items (`for i, x in h`: `i` counts from 0, so `x` is
  `h[i + 1]`), a table's keys in `pairs`' order, which Lua doesn't fix (`for k, v in h`: its pairs;
  a table with a `__pairs` metamethod always goes through it), a function's values until it returns
  `nil` (`string.gmatch`), and what a coroutine yields.
- Lua functions take no named arguments: calling one with them is an `ArityError`.
- A coroutine can't yield while a V2 function it called is still running: that `coroutine.yield`
  raises an error (`attempt to yield across a call into V2`), as Lua's own yields across a C
  call do. Yield before the call or after it returns.
- `import { f } from lua.mod` is `require("mod")`, which looks in the `.v2` file's folder and the
  project root first, so a `mod.lua` next to the script is found. `import lua.mod as m` gives the
  whole module as a handle.
- `os.exit()` raises a `ForeignError` (`e.data.exit_code`) instead of ending your program; V2's
  own `exit(3)` ends it.
- `error("text")` is a `ForeignError` whose `foreign_type` is `"error"`; `error({type =
  "ParseError", message = "bad input"})` names the type, and the table's other plain fields are
  `e.data`.

### C — `@c`, C++ — `@cpp`, Rust — `@rust`, Zig — `@zig`, Go — `@go`

- Found as `cc`/`gcc`/`clang` (C) and `c++`/`g++`/`clang++` (C++). Rust is `rustc`, Zig is `zig`,
  Go is `go` (with cgo, so it needs a C compiler too). Override with
  `[lang.c] program`, add flags with `[lang.c] flags`.
- Standards: C11, C++17, Rust edition 2021. Zig changes its language and standard library
  between versions: write a Zig block for the `zig` you have.
- See [chapter 11](#11-compiled-blocks) for how compiled blocks work.

### Built-in run languages


These work exactly like a custom `run` language ([13.1](#131-run-execute-a-file): output
printed, or the block's value as a `str`; args as `V2_ARG_<name>` variables; no `@export` or
`@import`), but need no `v2.toml`.

| Tag (aliases)          | Runs                            | File   | Needs                       |
| ---------------------- | ------------------------------- | ------ | --------------------------- |
| `ruby`                 | `ruby {file}`                   | `.rb`  | Ruby                        |
| `java`                 | `java {file}`                   | `.java`| Java 11+                    |
| `cs` (`csharp`)        | `dotnet run {file}`             | `.cs`  | .NET 10+                    |

```v2
let total = @ruby(n: 10) { puts (1..ENV["V2_ARG_n"].to_i).sum }
print("total ${total}")
```

- **Shells aren't built in.** V2 itself is the script, and `exec([...])` runs programs
  ([3.11](#311-builtins)). For shell syntax (pipes, globs), declare a shell as a run language in
  one line; `@sh`, `@bash` and `@pwsh` without one raise `UnknownLangError` with the line to write:

  ```v2
  lang sh { run: "bash {file}" }
  let branch = @sh { git branch --show-current }
  print("on branch ${branch}")
  ```

- A `java` block is one source file run directly; a `cs` block is a .NET file-based app.
- Configure them in `[lang.<tag>]` (`program`, `call_timeout`) or with `V2_LANG_<TAG>`
  ([14](#14-project-file-v2toml)); `v2 doctor` lists them.
- For `@export` / `@import` in one of these languages, declare a language with an adapter under
  another tag ([13.2](#132-adapter-full-importexport)). `@lua` is one built in ([Lua](#lua--lua)).

---

## 6. Sharing functions: `@export` and `import`

`@export` makes names from a block available. `import` brings them into V2 code, and `@import`
into another block.

```v2
@py geometry {
    import math
    def area(r):
        return math.pi * r * r
    def circumference(r):
        return 2 * math.pi * r
    @export { area, circumference }
}

import { area, circumference as circ } from geometry
print(area(2), circ(2))
```

### 6.1 `@export`

Inside a block, on its own line:

```text
@export { name1, name2 }
@export { * }
```

- The list may span several lines.
- `@export { * }` exports every function (and, in Python, class) the block **defines**. In `py`,
  `js`, `ts` and `lua` blocks it skips names starting with `_`; in Python it also leaves out names the
  block imported. In `js` and `ts` blocks it exports the top-level `function` declarations and
  every top-level `var` holding a function, including one set from `require(...)` (names from the
  block's `@import` lines are not included); list `const`, `let` and `class` names explicitly. In
  `lua` blocks it exports the block's global functions, not its args or imported names; list a
  table (an object, a module) explicitly. In
  compiled blocks it exports every non-`static`, non-`inline` function except `main` whose
  signature V2 can convert; the others are left out, and an import of one says why.
- In `py`, `js`, `ts` and `lua` blocks you may also export a constant, e.g. `@export { VERSION }`; V2
  copies its value when the block loads (a Lua table holding functions, like `Point` in
  [Lua](#lua--lua), comes as a handle). Compiled blocks export functions only.
- Exporting a class (Python) or constructor (JS) gives you a function that returns handles, and its
  own members work too, from a block or a package: `Temp.unit`, `Temp.parse("3")`, `Temp.unit = "F"`,
  `Path.cwd()` after `import { Path } from py.pathlib`. So do a function's own properties
  (`dayjs.extend` after `import { "default" as dayjs } from js.dayjs`). They belong to the object
  the name had when its first member was used: a block that binds the name to something else later
  changes what a call reaches, not what its members are.
- Every exported name is checked when the block loads; a missing name is an `ImportError`.
- A name that isn't a valid V2 name (JavaScript's `$x`) can be written in quotes: `@export { "$x" }`,
  and V2 code imports it in quotes too, with a V2 name after `as`: `import { "$x" as dx } from …`.
  Compiled blocks export functions by plain name; a quoted item there is a `SyntaxError`.
- If your foreign code has a line that really starts with `@export` or `@import` (for example a
  Python decorator with that name, or a CSS `@import` line in a template literal or a docstring),
  write `@@export` / `@@import` and V2 passes it through with a single `@`.

### 6.2 `import`

```text
import { name [as alias], ... } from SELECTOR       // V2 code
import MODULE_SELECTOR as alias                     // V2 code
@import { name [as alias], ... } from SELECTOR      // inside a block, on its own line
```

V2 code has one `import`: with a path it loads another V2 file ([3.10](#310-modules)), with a
list or a package selector it imports from blocks and packages. `@import` in V2 code is a
`SyntaxError` that names `import` (`in V2 code, @import is written import now`).

The **selector** says where to look:

| Selector           | Means                                                           |
| ------------------ | --------------------------------------------------------------- |
| `@py`              | all `@py` blocks in this file                                   |
| `stats`            | the block labeled `stats` (any language)                        |
| `@py.stats`        | exactly the `@py` block labeled `stats`                         |
| `py.statistics`    | the Python module `statistics` ([chapter 7](#7-importing-foreign-packages)) |
| `js.lodash`        | the npm package `lodash` (`ts.lodash` means the same)           |
| `lua.socket`       | the Lua module `socket`, as `require("socket")` finds it        |
| `v2`               | this file's V2 functions — only inside blocks ([chapter 8](#8-cross-language-calls-and-callbacks)) |

Aliases of a tag work in selectors: `@python.stats` is `@py.stats`, `python.os` is `py.os`. `@js`
and `@ts` blocks run in one worker, so `@js`, `@ts`, `@js.x` and `@ts.x` match blocks of either
tag. The whole-module form `import MODULE_SELECTOR as alias` only works with package selectors
like `py.numpy`, and only in V2 code. Inside a block it is a `SyntaxError`: use the language's own
import there (`import numpy as np` in a `@py` block).

An imported name is an ordinary V2 function in the scope where the `import` appears, and a
constant there (it can't be reassigned). Call it, pass it around, store it, or re-export it from a
V2 module. List every name you import: there is
no `import { * }`.

Inside a block, `@import` brings in functions only: naming a constant that a block or package
exports is an `ImportError` (`'VERSION' is a constant — pass it in as a block arg`), at the `@import`
when V2 can already tell, otherwise when the name is first called. From `v2`, a variable that holds
data (`let k = 5`) is one too (`'k' is an int, not a function`); one that holds `null`, or isn't
declared yet, may still be given a function before the block calls it.

### 6.3 Ambiguity rules

If a name is exported by two blocks and you import it from `@py` (all Python blocks), V2 cannot
guess which one you mean:

```text
ImportError: Import of 'mean' from '@py' is ambiguous (exported by blocks 'stats' and 'calc')
             — use @py.stats or @py.calc
```

- It doesn't matter which blocks have run: a block counts as soon as its `@export` list names the
  name, and a block with `@export { * }` counts once it has run.
- Naming a specific block (`stats` or `@py.stats`) always resolves the ambiguity.
- A block exported with `@export { * }` can still be imported selectively.

### Errors

| Situation                              | Message                                                     |
| -------------------------------------- | ----------------------------------------------------------- |
| name not exported                      | `'sprad' is not exported by 'stats' — did you mean 'spread'? (or should its @export say 'sprad'?)`, or, with no close name, `… (did the block @export it?)`; for a block with `@export { * }` it says what `*` leaves out |
| no block has that label                | `no block in this file is labeled 'stat' — did you mean 'stats'?`, or, with no close label, `…: a Python module is imported with py.stat, an npm package with js.stat` |
| the selector starts with a V2 module's name (`import "./lib.v2" as lib`) | the hint says so: `lib is a V2 module (import "./lib.v2" as lib): use lib.total directly; …`, or in a block, `…: a block gets its names through V2, as in let total = lib.total at the file's top level, then @import { total } from v2 in the block` |
| the block has no `@export`             | `block 'stats' exports nothing: add @export { mean } inside it` |
| block not loaded yet (V2 code)         | `block 'stats' has not run yet — move this import below it` |
| block not loaded yet when a block calls `x` | `block 'stats' has not run yet — 'x' can't be called before it loads` |
| block failed to load                   | `block 'stats' failed to load: <the original error>`        |
| ambiguous name                         | see 6.3                                                     |

Blocks without a label appear in messages as `@py block at main.v2:12`.

---

## 7. Importing foreign packages

You don't need a block to use a library. Import it directly:

```v2
import { mean, median } from py.statistics
import { chunk } from js.lodash

print(mean([1, 2, 3, 4]))           // 2.5
print(chunk([1, 2, 3, 4, 5], 2))    // [[1, 2], [3, 4], [5]]
```

- `py.name` imports a Python module; dotted names work: `import { join } from py.os.path`.
- `js.name` imports an npm package (or Node built-in, e.g. `js.fs`, `js.path`). Package names with
  unusual characters are quoted: `import { format } from js."date-fns"`,
  `import { z } from js."@scope/pkg"`. A local JavaScript file is a quoted relative path, from
  the `.v2` file's folder: `import { render } from js."./helpers.js"` (TypeScript:
  `ts."./helpers.ts"`). Node runs a TypeScript file as it is written, so its imports of other
  `.ts` files name them with `.ts` (`./math.ts`, not tsc's `./math.js` or `./math`), and a type
  or interface is imported with `import type`; the hint of either error says so. A type is gone
  when the file runs, so V2 can't import one either. Node has no JSX: a `.jsx` or `.tsx` file is
  compiled first, and you import the `.js` your build writes, unless a loader set through
  `NODE_OPTIONS` runs it (`NODE_OPTIONS="--require @babel/register"`).
- A JavaScript default export is imported by name: `import { "default" as dayjs } from js.dayjs`.
- `lua.name` is Lua's `require("name")`, dots included (`lua.socket.http`). A
  `name.lua` (or `name/init.lua`) in the `.v2` file's folder or the project root comes first,
  then Lua's own `package.path` and `package.cpath` (your `LUA_PATH`, `LUA_CPATH`, a LuaRocks
  tree). A module that isn't there is an `ImportError` whose hint says where Lua looked. As with
  `require`, a name is loaded once per run: a `.v2` file in another folder that imports the same
  name gets the module already loaded.
- **Whole module as a handle:** `import py.numpy as np` (or `lua.string as s`) gives you the module
  itself. If a JavaScript package *is* a function (`module.exports = function …`), the handle can be
  called directly. A function imported by name is a V2 `func`, and its own properties work too
  (`dayjs.extend`, [6.1](#61-export)).

```v2
import py.numpy as np
let a = np.array([1, 2, 3])
print(a.mean())                        // 2.0
print(to_data(np.multiply(a, 2)))    // [2, 4, 6] — use functions, not operators, on handles
```

Names that are V2 keywords can be imported with quotes: `import { "from" as rx_from } from js.rxjs`.

**Where packages come from.** V2 does not install packages for you. Install them with the
language's own tools and tell V2 where they are:

```bash
python -m venv .venv
.venv/bin/pip install pandas
npm install lodash                    # creates node_modules/ in the project root
```

```toml
[python]
venv = ".venv"
```

With uv, `uv add pandas` in your project (or `uv venv`, then `uv pip install pandas`) makes the
same `.venv` for that `v2.toml`, and `uv run v2 main.v2` works without one; uv's venvs have no pip.

Python looks in the `.v2` file's folder, the project root, then its normal module path (your
`PYTHONPATH`; the standard library; installed packages — the venv's, when one is set). The project
root, the venv and the `v2.toml` are the script's you run: a `.v2` file imported from another
project uses them too, and only its own folder is added for its `.py` files. A module is named by
its dotted name from one of these folders (`py.stages.clean` for `stages/clean.py`), not by a path;
for a folder outside them, add it to `sys.path` in a `@py` block first. Node looks the way Node
always does: in the `node_modules` folders from the `.v2` file's folder upwards (so your project's
is found), then in your own `NODE_PATH` if you set one. (A Yarn Plug'n'Play project has no
`node_modules`: `nodeLinker: node-modules` in its `.yarnrc.yml` makes one, as the hint says.)
`js.pkg` loads a package the way `require()` does. Packages that only ship as ES modules work too,
except the rare one whose `package.json` `exports` offers only an `import` entry: load that one in a
`@js` block, `async function load() { return await import("pkg") }`, as the error's hint shows. A
package with an `import` build and a `require` build gives V2 its `require` one: a name only the
`import` build has is an `ImportError` whose hint names both files and shows that `import()` way (a
`.mjs` or `.ts` file of yours that imports the package gets the `import` build). A local
`helpers.py` next to your `.v2` file is importable as `py.helpers`.

One Python worker serves every `.v2` file in a run, so two local modules with the same name in
different folders collide: importing the second is an `ImportError` that names both files, and so
is a local module named like one Python has already loaded (`json`, `numbers`). Give yours another
name. Likewise a JavaScript package imported by
bare name is loaded once per run, from the folder of the first `.v2` file that imports it: a
later `.v2` file whose folder has another copy (in its own `node_modules`) gets the first one too,
and V2 says so once on stderr, `note: js.legacy from … resolves to …, but this run already loaded
…`. A block's `require()` still looks from its own file's folder.

A module that doesn't exist is an `ImportError` carrying the foreign message
(`No module named 'pandas'`), raised at the `import`, or when the language starts or at the first
call if the `import` [waited](#when-a-language-starts). Its hint says what to check or install. A
`require()` or `import()` in a `@js` or `@ts` block of a package Node can't find is a
`ForeignError` from the block, with the same hint.

---

## 8. Cross-language calls and callbacks

Blocks import too, with `@import` **inside** them, so every language can call every other — and V2
itself.

```v2
@py calc {
    def square(x):
        return x * x
    @export { square }
}

@js report {
    @import { square } from calc
    @import { mean } from py.statistics
    function summary(xs) {
        return `squares: ${xs.map(x => square(x))}, mean: ${mean(xs)}`;
    }
    @export { summary }
}

import { summary } from report
print(summary([1, 2, 3]))
```

Inside a block, imported names are ordinary functions of that language. Calls are synchronous:
the JavaScript above simply gets the Python result back. (Note `xs.map(x => square(x))` rather
than `xs.map(square)`: JavaScript's `map` passes three arguments, and the Python function only
takes one.) An imported function is looked up when it is called, so the block it comes from only
has to have run by then.

### 8.1 Calling V2 from a block

The selector `v2` imports this file's top-level V2 functions into a block:

```v2
func log_line(msg) {
    print("[log] ${msg}")
}

@py {
    @import { log_line } from v2
    log_line("hello from Python")
}
```

### 8.2 Passing functions as callbacks

V2 functions, named or anonymous, can be passed to foreign code, and foreign functions to other
languages — including ones you got back as values (callable handles, 9.2):

```v2
@py sorter {
    def sort_by(items, key):
        return sorted(items, key=key)
    @export { sort_by }
}
import { sort_by } from sorter

let people = [{name: "Ada", age: 36}, {name: "Grace", age: 85}, {name: "Linus", age: 21}]
let by_age = sort_by(people, p => p.age)
print(by_age.map(p => p.name))            // ["Linus", "Ada", "Grace"]
```

Python calls the V2 function once per item; each call crosses back into V2 and returns.

JavaScript calls a callback with everything it has (`xs.map(f)` passes the item, its index and the
array), and a JavaScript function ignores what it doesn't take. A V2 function called from
JavaScript does the same, passed in or brought in with `@import { f } from v2`, so `xs.map(f)` and
`xs.forEach(f)` work with `func f(x)`; one with `...rest` gets them all. From Python, extra arguments are an `ArityError`, as they are in Python.
Fewer arguments than the V2 function declares are an `ArityError` from both, as in V2 itself (Node
often calls back with fewer, as `emitter.emit("data")` does): give such parameters a default,
`(x, y = null) => …`.

A V2 function that foreign code keeps (a listener, a callback stored on an object) keeps the
variables it uses alive until the foreign side lets go, and so the ones another function made in
the same function or block uses; the others are released when that function or block ends (one
holding a block keeps them all).
Python lets go at once; JavaScript when its garbage collector next runs, which V2 asks for after
every 200 or so V2 functions it hands over. If a variable the callback uses holds the foreign
object that keeps the callback, neither side can let go: give the callback what it needs as an
argument, or set that variable to `null` once it is done.

### 8.3 Compiled code calling other languages

Compiled blocks can import too. Because C, C++, Rust, Zig and Go have no common dynamic data type,
imported functions there take and return **JSON text** (see [11.6](#116-calling-other-languages-from-compiled-code)):

```v2
@rust stats {
    @import { mean } from py.statistics
    fn average(a: f64, b: f64) -> f64 {
        let json = mean(&format!("[[{}, {}]]", a, b)).expect("python failed");
        json.parse().unwrap()
    }
    @export { average }
}
import { average } from stats
print(average(3.0, 4.0))   // 3.5 — Rust called a Python library
```

### 8.4 Rules

- Calls may nest (V2 → Python → V2 → JavaScript …) up to 64 levels deep. A call from one block's
  language straight into another's (an `@import` inside a block) goes through V2, so it counts as
  two.
- Each call between processes takes about 10 microseconds, and each run of a `@js` action block
  about 0.4 ms: keep tight loops inside one language (["Is it fast?"](#faq) says how).
- A JavaScript function that returns a Promise is awaited, except while JavaScript is itself
  waiting on a cross-language call it made (JS → … → this JS function): its event loop can't run
  then, so returning a Promise is an error. Likewise a Python coroutine is awaited unless Python is
  already running an event loop on that thread (an async Python function called into V2, which
  called back into Python). An async generator (Python's `async def` with `yield`, JavaScript's
  `async function*`) can't be walked by V2's `for`, which doesn't await each item: collect it in its
  language (`@js(h) { Array.fromAsync(h) }`; in Python, an async function a block exports, as in
  `async def collect(h): return [x async for x in h]`) and loop over the list; the error's hint
  says so.
- A call into another language waits for its answer (awaited, for an async function) and gives
  the value, not a Promise or coroutine. So `Promise.all` over such calls gets their values one
  after another, and `asyncio.gather` refuses them (`TypeError: An asyncio.Future, a coroutine or
  an awaitable is required`) once it has made them, one after another: keep the concurrent part
  in one language.
- Foreign code can call into V2 (an imported function or a V2 callback) only while V2 is waiting
  on that language — during a call or block V2 started. A call from a timer, background thread or
  event handler that fires while its worker is idle fails with an error inside the foreign
  language. A callback can be stored and used again during a later call.
- JavaScript timers, sockets and other async work run only while V2 is waiting on a JS Promise
  (and for a moment right after each call returns): to let them finish, export an async function
  and call it. When the program ends, what is still waiting runs, as Node runs it after a script,
  for at most a second (as Python's threads get), and an error in it ends the run with exit code 1.
  A language still running after that second is stopped (the exit code doesn't change), and a
  note on standard error says so: `v2: note: Python was still running 1 s after the script ended …`.
  On a busy computer the time that a language waits for a CPU doesn't count, up to 10 seconds in all.
- A foreign function may only call V2 from the thread V2 called it on. A Python thread pool that
  maps a V2 function (`ThreadPoolExecutor().map(score, xs)`) gets an error that says so: do the
  threaded work in Python and call V2 with the results. Callbacks Python runs in its own helper
  threads (`Pool.apply_async(callback=…)`, `Future.add_done_callback`) can't be V2 functions
  either (a `multiprocessing` pool then hangs): loop over `imap_unordered` or `as_completed` in
  the block and call V2 there.
- When an imported function (another language's, or V2's) throws, the foreign code that called it
  gets a `V2Error` exception with `type`, `message`, `data`, `lang` and `foreign_type`. The name is
  there in Python and JavaScript without importing anything: `except V2Error as e:`,
  `e instanceof V2Error`.

---

## 9. Values across the boundary

### 9.1 What gets copied

Plain data is **copied** when it crosses between languages:

| V2      | Python              | JavaScript                         | Lua                       | C / C++                   | Rust            |
| ------- | ------------------- | ---------------------------------- | ------------------------- | ------------------------- | --------------- |
| `null`  | `None`              | `null` (`undefined` becomes `null`) | `nil` (in lists and dicts `V2.null`) | `NULL` for `const char*` and pointer parameters; a NULL result is `null` | — |
| `bool`  | `bool`              | `boolean`                          | `boolean`                 | `bool`                    | `bool`          |
| `int`   | `int`               | `number` (from ±2⁵³ on: `BigInt`)  | integer                   | `int`, `long`, `int64_t`… | `i8`…`i64`, `u8`…`u64` |
| `float` | `float`             | `number`                           | float                     | `float`, `double`         | `f32`, `f64`    |
| `str`   | `str`               | `string`                           | string (UTF-8 only)       | `const char*` / `std::string` | `&str` / `String` |
| `bytes` | `bytes`             | `Buffer`                           | `V2.bytes(s)`             | —                         | —               |
| `list`  | `list` (tuples come back as lists) | `Array`             | table with keys 1..n (`{}` too) | a pointer, `double*` (11.2) | `&[T]`, `&mut [T]`, `Vec<T>` (11.2) |
| `dict`  | `dict` (string keys) | plain object (keys that look like numbers come first, as JavaScript orders them) | table with string keys (`V2.dict()` for an empty one) | a struct (11.2); for other dicts pass `to_json(x)` as a `str` | a `#[repr(C)]` struct (11.2); for other dicts pass `to_json(x)` as a `str` |
| `func`  | callable            | function                           | function                  | function pointer (11.2)   | `extern "C" fn` (11.2) |

JSON text is used automatically only when compiled code calls other languages through `@import`
([11.6](#116-calling-other-languages-from-compiled-code)).

Only plain `list`, `tuple` and `dict` values convert; subclasses such as `namedtuple`, `OrderedDict`
or `Counter` come back as handles (9.2), and so does a JavaScript object with methods of its own,
which would lose `this` as a copy, or a Lua table with a metatable, with functions by name, or with
keys that are neither 1 to n nor all strings. Subclasses of `int`, `float` and `str` arrive as the
plain value, so an `IntEnum` member is just its number. Functions go *into* foreign code as
callables. Foreign functions, methods and classes that come *back* as values are callable handles
(`type()` says `"handle"`); names you bring in with `import` are ordinary `func` values, and passed
back to their own language they arrive as the original function or class.

Because data is copied, a Python function that changes a list you passed in does **not** change your
V2 list. Return the new value instead. One value crossing between processes can't exceed 64 MiB as
sent (its JSON text, a little longer than the data; `bytes` a third longer), and V2 data sent out
can't be nested more than 256 lists, dicts or errors deep (`ConvertError`); data coming back that
deep stays a handle from the 257th level on (in the items a `for` loop gets from a handle, two
levels sooner, three in a mapping's values).

Numbers keep their kind: `1.0` stays a float in Python. JavaScript cannot tell `1.0` from `1`, so
a whole-number JS `number` arrives in V2 as an `int` (beyond the 64-bit range, as a `float`).
Integers are range-checked when they go into
compiled code (`ConvertError` if 300 is passed as a `uint8_t`).

### 9.2 Handles: everything else

A value that isn't plain data — a `datetime`, a class instance, a pandas `DataFrame`, a set, a
Python int too big for 64 bits, a JS `Map` — comes back as a **handle**: a reference to the live
object inside the other language.

```v2
import py.pandas as pd

let df = pd.read_csv("sales.csv")
print(len(df))                       // number of rows
print(df.columns)                    // attribute access
let top = df.nlargest(3, "revenue")  // method call returns another handle
for row in top.itertuples() {        // iterate a foreign iterable
    print(row.region, row.revenue)
}
print(df["revenue"].sum())           // indexing, then a method
```

What you can do with a handle:

| Operation              | Example                    |
| ---------------------- | -------------------------- |
| read / write attribute | `h.name`, `h.name = "x"`   |
| call a method          | `h.method(1, key: 2)`      |
| call it                | `h(3)`                     |
| index                  | `h["col"]`, `h[0]`, `h[k] = v` |
| length                 | `len(h)`                   |
| iterate                | `for x in h { }`, `for i, x in h { }` |
| print / `str(h)`       | the foreign text form      |
| convert to data        | `to_data(h)`               |

Iterating a Python mapping, a JS `Map` or a Lua table that isn't a list works like a dict:
`for k in h` gives keys, `for k, v in h` keys and values. With two variables, a Python object with an `items()` method (a
pandas Series or DataFrame) gives keys and values too, from `items()`, while one variable gives
what Python's own `for` gives. Other handles give items, or index and item with two variables:
V2 never unpacks pairs, so `for k, v in h.items()` is a `TypeError` that says to write
`for k, v in h` (`h.iterrows()`: loop over `h.itertuples()` instead).

`to_data(h)` asks the handle's language to turn the object into plain data. Call it on the object itself:
a value that has already arrived keeps the handles inside it as they are. Containers are converted
recursively; Python sets and JS `Set`s become lists, JS typed arrays (`Float64Array`, …) lists of
their numbers, JS `Map`s become dicts, and mapping keys that
are numbers, booleans or `None`/`null` become strings in V2's `str()` form (`1` → `"1"`, `True` → `"true"`, so a
pandas Series with the default index gives `{"0": …, "1": …}`). Other objects use their
`to_dict()` method if they have one, otherwise `tolist()`. A Lua table converts by 9.1's rule,
its metatable ignored, so an object gives its fields. Anything else — a `datetime`, a class
instance without those methods, an int beyond 64 bits, other key types, two keys that become the
same string (`1` and `"1"`) — is a `ConvertError`. For a value it can't convert, the message names
a block that makes plain data of it, for an item of the object (a pandas Series of dates) one that
converts the whole object, and for an item deeper inside, or among items of other types, what to do
with each such item:
`an item of h has the type pandas.Timestamp: … as in @py(h) { h.astype(str).tolist() }`. For a key
of another type, the hint names a block that makes the keys strings; in Python, a key of what the
object's `to_dict()` gave (a pandas Series indexed by dates) gets one in the message:
`a key of h has the type pandas.Timestamp: … as in @py(h) { __import__("json").loads(h.to_json(date_format="iso")) }`.
A pandas object or numpy array that a sample of it shows clearly over the 64 MiB limit (9.1) is
refused before it converts. A DataFrame or Series too big gets a hint, for a DataFrame
`convert part of it, as in to_data(df.head(1000)), or keep it in Python and write it to a file: df.to_parquet(path)`
(a Series: `to_csv`).

**Handle rules:**

- Arithmetic and comparison operators (`+`, `*`, `<`, …), `in` and slicing don't apply to handles
  (`TypeError`); `==` only checks whether two handles are the same object. Do the work inside a
  block — `@py(df) { df["revenue"] * 1.2 }` — call a function (`np.multiply(a, 2)`), or convert
  with `to_data(h)`.
- A handle belongs to its language. Passing a Python handle to a JavaScript function is a
  `ConvertError` — convert it with `to_data(h)` first (for a date, a time or a `Decimal`, which
  `to_data` can't convert, the message names the block that can: `@py(h) { h.isoformat() }`). A callable handle (a function, method,
  class or callable object) is the exception: the other language gets a function that calls it.
- A handle stays valid as long as V2 keeps a reference to it. V2 tells the worker when it can let
  the object go.
- Handles are always truthy and cannot be dict keys.

---

## 10. Errors across the boundary

A foreign exception becomes a normal V2 error you can catch:

```v2
@py risky {
    def ratio(a, b):
        return a / b
    @export { ratio }
}
import { ratio } from risky

try {
    ratio(1, 0)
} catch e {
    print(e.type)          // ForeignError
    print(e.foreign_type)  // ZeroDivisionError
    print(e.message)       // division by zero
    print(e.lang)          // py
}
```

Uncaught, it prints the foreign stack **with `.v2` line numbers**, mixed into the V2 stack:

```text
main.v2:3:16: ForeignError: ZeroDivisionError: division by zero
    return a / b
           ^
  at ratio (main.v2:3, in @py risky)
  at main.v2:9
```

A V2 error thrown inside a callback travels through the foreign code and comes back to V2 with
its original type.

### Language errors

| Error               | When                                                                  |
| ------------------- | --------------------------------------------------------------------- |
| `UnknownLangError`  | a block or selector uses a tag that is neither built in nor declared (in `v2.toml` or with a `lang` statement) |
| `LangNotFoundError` | the language's toolchain isn't installed, is too old, or can't start — including a configured command or venv that doesn't exist (message includes how to fix it) |
| `LangCrashError`    | the language's worker process died; every later use of that language fails too |
| `TimeoutError`      | a language took longer than `startup_timeout` to start, or a call ran longer than `call_timeout`; a language with a worker (py, js, lua, a custom one with an adapter) is stopped for the rest of the run, so later uses of it raise `LangCrashError` |
| `ExitError`         | a compiled program or `run` language block exited with a non-zero status |
| `ConvertError`      | a value couldn't cross (e.g. a non-callable handle sent to another language, or a value over 64 MiB), or doesn't fit a C type (range, NUL inside a string, `null` for a `std::string`/`&str`, …), or a native result doesn't fit V2 (an unsigned value above the `int` range, a returned string that isn't valid UTF-8) |
| `BuildError`        | a compiled block failed to compile (compiler output, `.v2` line numbers) |
| `ForeignError`      | the foreign code threw an exception                                   |
| `ProtocolError`     | a language's adapter broke the protocol (custom languages)            |
| `LibraryError`      | a native library couldn't be loaded, or a declared function isn't in it |

The old names `EngineUnknown`, `EngineNotFound`, `EngineCrashed`, `EngineTimeout`,
`EngineExitError`, `MarshalError` and `FFILoadError` are no longer raised: compare `e.type` with
the names above.

### Skip if missing

```v2
if has_lang("rust") {
    // use the Rust block
} else {
    print("Rust not installed; using the slow path")
}
```

Call the optional language's functions only inside the `if`: naming one as a value
(`let f = has_lang("js") ? fast : slow`) loads its `import` at its own line, where a
missing language is an error.

---

## 11. Compiled blocks

A compiled block with `@export` (C, C++, Rust, Zig or Go) is built into a native library the first
time it is needed, cached, loaded into the V2 process and called directly — no worker process, no
per-call overhead beyond converting arguments.

### 11.1 You write normal functions

```v2
@c fastmath {
    #include <math.h>
    double hypot3(double x, double y, double z) {
        return sqrt(x * x + y * y + z * z);
    }
    @export { hypot3 }
}

@cpp words {
    #include <string>
    #include <algorithm>
    std::string reversed(std::string s) {
        std::reverse(s.begin(), s.end());
        return s;
    }
    @export { reversed }
}

@rust primes {
    fn count_primes(limit: u32) -> u32 {
        (2..limit).filter(|n| (2..*n).take_while(|d| d * d <= *n).all(|d| n % d != 0)).count() as u32
    }
    @export { count_primes }
}

@zig stats {
    fn mean(xs: []const f64) f64 {
        var sum: f64 = 0;
        for (xs) |x| sum += x;
        return sum / @as(f64, @floatFromInt(xs.len));
    }
    @export { mean }
}

@go loud {
    import "strings"
    func shout(s string) string {
        return strings.ToUpper(s) + "!"
    }
    @export { shout }
}

import { hypot3 } from fastmath
import { reversed } from words
import { count_primes } from primes
import { mean } from stats
import { shout } from loud

print(hypot3(1, 2, 2))          // 3.0
print(reversed("stressed"))     // desserts
print(count_primes(100000))     // 9592
print(mean([1.0, 2.0, 4.5]))    // 2.5
print(shout("hi"))              // HI!
```

You don't write `extern "C"`, `#[no_mangle]`, Zig's `export` or any other export boilerplate: V2
generates a small C-compatible wrapper for each exported function. The wrapper also catches Rust
panics, C++ exceptions, Zig errors and Go errors and panics and turns them into a `ForeignError`
instead of crashing your program.

**Files next to the script.** The `.v2` file's folder is an include directory for C and C++, so
`#include "helpers.h"` finds a header there, and native libraries the block links against are found
there when it loads (only for a block with `@export`; the libraries of one without it, which runs as
a program ([11.4](#114-compiled-action-blocks-run-a-program)), must be where the system looks). In
`flags`, a path starting with `./` or `../` — on its own or right after `-I` or `-L` — is relative
to the folder of the `v2.toml`.

### 11.2 Types

V2 reads each exported function's signature from the source. Supported types:

| Kind      | C / C++                                                   | Rust                      | Zig                       | Go                        | V2 value |
| --------- | --------------------------------------------------------- | ------------------------- | ------------------------- | ------------------------- | -------- |
| integers  | `char`, `short`, `int`, `long`, `long long`, `unsigned …`, `int8_t`…`uint64_t`, `size_t` | `i8`…`i64`, `u8`…`u64`, `isize`, `usize` | `i8`…`i64`, `u8`…`u64`, `isize`, `usize`, `c_int`, `c_long`, … | `int`, `int8`…`int64`, `uint`…`uint64`, `uintptr`, `byte`, `rune` | `int` |
| floats    | `float`, `double`                                         | `f32`, `f64`              | `f32`, `f64`              | `float32`, `float64`      | `float` (an `int` argument is converted) |
| bool      | `bool`                                                    | `bool`                    | `bool`                    | `bool`                    | `bool`   |
| text in   | `const char*`, `std::string`                              | `&str`, `String`          | `[]const u8`              | `string`                  | `str`    |
| text out  | `const char*`, `char*`, `std::string`                     | `String`                  | `[]const u8`              | `string`                  | `str`    |
| nothing   | `void`                                                    | `()` / no return type     | `void`                    | no result                 | `null`   |
| lists     | a pointer to a number, `bool`, pointer or struct (`double* xs`, `const int* xs`) | `&[T]`, `&mut [T]`, `Vec<T>` | `[]const T`, `[]T`  | `[]T`                     | `list` |
| dicts     | a struct, by value or by pointer                          | a `#[repr(C)]` struct `S`, `&S`, `&mut S` | an `extern struct` `S`, `*const S`, `*S` | a struct type `S`, `*S` | `dict` |
| callbacks | a function pointer (`int (*f)(int)`)                      | `extern "C" fn(i64) -> i64` | `*const fn (i64) callconv(.c) i64` | `func(int64) int64`   | function |
| pointers  | any other pointer (`void*`, `FILE*`)                      | —                         | —                         | —                         | native pointer |

Lists, dicts and callbacks work as they do for `extern` ([12.1](#121-structs)-[12.3](#123-callbacks)):

```v2
@c geo {
    typedef struct { double x, y; } point;
    point mid(point a, point b) {
        point m = {(a.x + b.x) / 2, (a.y + b.y) / 2};
        return m;
    }
    void scale(double* xs, int n, double k) {
        for (int i = 0; i < n; i++) xs[i] *= k;
    }
    int apply(int (*f)(int), int x) { return f(x); }
    @export { mid, scale, apply }
}
import { mid, scale, apply } from geo
print(mid({x: 0.0, y: 0.0}, {x: 4.0, y: 2.0}))    // {"x": 2.0, "y": 1.0}
let xs = [1.0, 2.0, 3.0]
scale(xs, len(xs), 10.0)
print(xs)                                         // [10.0, 20.0, 30.0]
print(apply(n => n * n, 7))                       // 49
```

- A list or a dict is copied in for the call, and the function's changes are copied back after
  it, unless the pointer is `const` (in Rust: `&mut` copies back, `&` and `Vec<T>` don't; in Zig:
  `[]T` and `*S` copy back, `[]const T` and `*const S` don't; in Go: `[]T` and `*S` copy back,
  `S` doesn't).
- C and C++ read the structs, typedefs and enums the block defines above the function, as
  `extern` reads them (unions, bitfields and packed layouts are refused, and so is a type
  defined one way under `#if` and another under `#else`). Rust takes structs marked
  `#[repr(C)]` (not `packed` or `align`), whose fields are numbers, `bool`, arrays `[T; N]` or
  such structs. Zig takes `extern struct`s whose fields are numbers, `bool`, arrays `[N]T` or such
  structs; Go, the block's struct types whose fields are numbers, `bool`, arrays `[N]T` or such
  structs (no embedded fields).
- Results: a struct comes back as a dict, a Rust `Vec<T>` or a Zig or Go slice as a list, a C
  pointer to a type V2 knows as a typed pointer ([12.2](#122-pointers-out-parameters-and-arrays)),
  a callback V2 made as its V2 function, any other as a native pointer.
- A Zig function may return an error union (`!T`, `E!T`): an error comes back as a `ForeignError`
  whose `foreign_type` is `"error"` and whose message is the error's name (`DivisionByZero`).
- A Go function may return an `error` last (`(T, error)` or `error`): a non-nil one comes back as a
  `ForeignError` whose `foreign_type` is its Go type (`*errors.errorString`, `*fs.PathError`) and
  whose message is `err.Error()`. A panic comes back as a `ForeignError` too (`foreign_type`
  `"panic"`), at its line, and the library keeps working.
- A V2 function passed as a callback stays valid for the rest of the run, as in
  [12.3](#123-callbacks).

```v2
@rust stats {
    #[repr(C)]
    pub struct Span { pub lo: f64, pub hi: f64 }
    fn span(xs: &[f64]) -> Span {
        let lo = xs.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        Span { lo, hi }
    }
    fn doubled(xs: &[i64]) -> Vec<i64> { xs.iter().map(|x| x * 2).collect() }
    fn bump(xs: &mut [i64]) { for x in xs.iter_mut() { *x += 1; } }
    fn twice(f: extern "C" fn(i64) -> i64, x: i64) -> i64 { f(f(x)) }
    @export { span, doubled, bump, twice }
}
import { span, doubled, bump, twice } from stats
print(span([3.0, 1.0, 2.0]))          // {"lo": 1.0, "hi": 3.0}
print(doubled([1, 2, 3]))             // [2, 4, 6]
let ys = [1, 2]
bump(ys)
print(ys)                             // [2, 3]
print(twice(n => n + 10, 1))          // 21
```

```v2
@zig shapes {
    const Pt = extern struct { x: f64, y: f64 };
    fn farthest(ps: []const Pt) Pt {
        var best = ps[0];
        for (ps) |p| {
            if (p.x * p.x + p.y * p.y > best.x * best.x + best.y * best.y) best = p;
        }
        return best;
    }
    fn double(xs: []i64) void {
        for (xs) |*x| x.* *= 2;
    }
    fn ratio(a: i64, b: i64) !i64 {
        if (b == 0) return error.DivisionByZero;
        return @divTrunc(a, b);
    }
    @export { farthest, double, ratio }
}
import { farthest, double, ratio } from shapes
print(farthest([{x: 1.0, y: 0.0}, {x: 3.0, y: 4.0}]))    // {"x": 3.0, "y": 4.0}
let ns = [1, 2, 3]
double(ns)
print(ns)                                                 // [2, 4, 6]
try {
    ratio(1, 0)
} catch e {
    print(e.foreign_type, e.message)                      // error DivisionByZero
}
```

For anything else (a map, or outside C and C++ a list of strings), pass JSON text as a string and
parse it on the other side, or export a function with a simpler signature. If V2 can't read a
signature (heavy macros, templates, overloads), export a small wrapper function with a plain
signature that calls it.

**Who frees returned strings:** a returned `const char*` must point to memory that stays valid
(a literal or a static buffer); V2 copies it. A returned `char*` must come from `malloc`; V2
copies it and frees it. A Rust `String`, a C++ `std::string` and Go's strings and slices are
handled for you. A Zig slice (text or a list) is copied and never freed: return a literal, static
data or memory you keep.

**`null` and named arguments:** a `const char*` parameter accepts `null` (passed as `NULL`), and
so does a C pointer; `std::string`, `&str`, `String`, Rust slices, `Vec` and references don't,
nor do Zig's and Go's (`ConvertError`). Native functions take
positional arguments only — named arguments are an `ArityError`.

### 11.3 State

The library stays loaded until the program ends, so `static` variables, Rust `static`s, Zig's
top-level `var`s and Go's package variables keep their values between calls.

**Go: one library per program.** Go can't load two of its runtimes into one process, so the
first time a Go block with `@export` is needed, V2 builds every such block of the program (the
script and the files it imports) into one library, each block in a package of its own, so their
names never clash. A block that doesn't compile fails alone: its `BuildError` comes when it is
reached, and the others work.

### 11.4 Compiled action blocks: run a program

A compiled block **without** `@export` is built as a small program and run, as a statement or as
an expression ([4.5](#45-getting-values-out-blocks-as-expressions)).

```v2
@rust {
    fn main() {
        println!("Hello from Rust!");
    }
}

let answer = @c {
    printf("%d", 6 * 7);
}
print(answer)    // 42
```

If there is no `main` function, V2 wraps the block in one: `#include` and `use` lines stay at the
top, and C/C++ wrappers also include `<stdio.h>`, `<stdlib.h>` and `<string.h>`. A wrapped C or C++
block can only contain statements — to define helper functions, write `main` yourself (Rust allows
functions inside `fn main`, so a wrapped Rust block may define them). A Zig block's statements go
inside `pub fn main() !void`, so, as in C, a Zig block with helper functions writes `pub fn main`
itself. Zig programs and libraries link the C library, so `extern "c"` functions such as `printf`
work. A Zig program's panic prints `panic: <message>` and ends it (`ExitError`); V2 gives Zig
programs that light panic handler, and no segfault handler, so a small program builds in a fraction
of a second instead of compiling Zig's stack-trace printer (one that uses `std.debug.print` or
`std.fmt` takes a few seconds). A program that declares its own `panic` or `std_options` keeps them.
A Go block gets `package main`; without `func main`, its `import` lines stay at the top and its
statements go inside `func main() { … }` (helper functions need `func main` of your own).

The program's error output is shown live. A non-zero exit status raises `ExitError`; the
last part of the error output is in `e.data.stderr`.

### 11.5 The build cache

The first run of a compiled block compiles it (Rust, Zig and Go take a second or a few); later runs
load the cached library instantly without touching the compiler, so a cached block keeps working
even if the compiler is gone. The cache key covers the source and the local headers it includes
(`#include "x.h"` found beside the including file or the `.v2` file, not through `-I` flags), the
flags and any configured `program`, so changing any of them rebuilds. Updating a compiler rebuilds
nothing: run `v2 cache clean` to rebuild with the new one. A cached library that is damaged is
rebuilt automatically. The cache lives in your user folder (`~/.v2/cache/build`), never inside the
project, and keeps every version it built until `v2 cache clean` empties it (along with the
toolchain probe cache).

Compiler errors are reported as a `BuildError` with line numbers pointing into your `.v2` file.

**Go modules.** A `@go` block names the modules it needs in `// require:` lines, as `go.mod`
does (`// require: github.com/google/uuid v1.6.0`); the first build downloads them (the network,
unless Go has them already).

**Cargo crates.** A `@rust` block names the crates it uses in `// crate:` lines, written as in
`Cargo.toml`'s `[dependencies]`:

```v2
@rust dice {
    // crate: fastrand = "2"
    fn roll() -> u32 {
        fastrand::u32(1..=6)
    }
    @export { roll }
}
import { roll } from dice
print(roll() <= 6)    // true
```

- A version (`"2"`), or a table: `{ version = "1", features = ["derive"] }`, or a crate of your
  own, `{ path = "./mylib" }` (relative to the `.v2` file's folder).
- A block with crates is built with `cargo` (the one beside the `rustc` V2 uses, else the one on
  `PATH`; without it, `LangNotFoundError`). The first build downloads and compiles the crates (a
  version needs the network, unless cargo has it already); later builds reuse them. The result
  is cached as any block is: changing a crate line, or a file of a `path` crate, rebuilds (a
  crate that one depends on in turn isn't watched: `v2 cache clean` rebuilds).

### 11.6 Calling other languages from compiled code

An `@import` inside a compiled block generates, for each name, a function that takes the
arguments as a **JSON array** and returns the result as **JSON text**:

| Language | Generated function for `@import { mean } from py.statistics`          |
| -------- | ---------------------------------------------------------------------- |
| C / C++  | `const char* mean(const char* args_json)` — returns `NULL` on error; `v2_last_error()` gives the message; the result stays valid until the next V2 call |
| Rust     | `fn mean(args_json: &str) -> Result<String, String>`                   |
| Zig      | `fn mean(args_json: [:0]const u8) error{V2}![:0]const u8` — on `error.V2`, `v2.lastError()` gives the message; the result stays valid until the next V2 call |
| Go       | `func mean(argsJSON string) (string, error)`                           |

See the example in [8.3](#83-compiled-code-calling-other-languages).

Inside compiled blocks `@import { names } from SELECTOR` works only in blocks that `@export`
something — a program-style block runs as a separate process and can't call
back into V2. Each imported name (its alias, if it has one) must be a valid identifier of the
block's language; rename it with `as` otherwise. Breaking these rules is a `SyntaxError`.

### 11.7 Limits

- A crash in C or C++ code (a bad pointer, a segfault) takes down the whole V2 process — native
  code is not sandboxed. So does native code calling `exit()` or `abort()`.
- Exported functions run inside the V2 process, so `call_timeout` doesn't apply to them
  ([14](#14-project-file-v2toml)), and they share standard input with V2's `input()` — don't read
  stdin from them.
- A Zig panic (an integer overflow, an index out of bounds, `unreachable`, `@panic`) ends the
  program: Zig can't unwind, so V2 prints it as an uncaught `ForeignError` (`foreign_type`
  `"panic"`) at the call and exits with status 1, and `try` can't catch it. Zig blocks build with
  `-O ReleaseSafe`, which keeps those checks; `flags = ["-O", "ReleaseFast"]` in `[lang.zig]`
  drops them.
- A Go panic in a goroutine of your own that nothing recovers ends the program (Go's rule), and
  so does one in a Go block's package initialization (`var re = regexp.MustCompile(…)` with a
  bad pattern), when the program's Go library loads; `os.Exit` ends V2 as C's `exit()` does. A
  goroutine can't call V2: only the call V2 made, on its thread, can. A Go block may use cgo
  (`import "C"` after its preamble).
- Unions, C++ references (but `const std::string&`) and `enum class`, Rust `Option`, Zig optionals,
  Go maps, interfaces and channels, tuples, generic types (Zig's `anytype` and `comptime`
  parameters) and, in Rust, Zig and Go, enums and strings inside lists or structs (C and C++ take
  `const char*` there) are not supported as parameters; use JSON text.

---

## 12. Native libraries: `extern`

`extern` calls functions in an **existing** native library (a `.so`) with no
compiler involved. You describe the functions with ordinary C declarations — copy them straight
from the library's header.

```v2
extern "m" {
    double cos(double x);
    double pow(double base, double exponent);
}
print(cos(0))          // 1.0
print(pow(2, 10))      // 1024.0

extern "c" as c {
    int abs(int x);
}
print(c.abs(-3))       // 3
```

- `extern "lib" { ... }` puts the functions in the current scope; `extern "lib" as name { ... }`
  puts them under `name.`.
- **Library names:**
  - `"c"` means the C runtime and `"m"` the math library.
  - A bare name is searched as a library: `sqlite3` → `libsqlite3.so` (the highest version there
    is, `libsqlite3.so.0`, when there's no plain `.so`).
  - A path (`"./native/libfoo.so"`) is used as given (relative to the `.v2` file).
  - Search order: the `.v2` file's folder, then the system's normal search.
- **Types:** the same scalar types as compiled blocks (11.2), plus pointers, structs and function
  pointers:
  - `const char*` parameters take a V2 `str` (converted to a NUL-terminated copy for the duration of
    the call) or `null`; a returned `const char*` is copied into a `str`. A returned `char*` is a
    pointer, not text: declare the function `const char*` to get a `str` (V2 doesn't free it).
  - A pointer you get from one function and pass to another (`void*`, `FILE*`, `sqlite3*`) is a
    **native pointer**: V2 keeps it as it is. `null` is the NULL pointer. A pointer to a type V2
    knows does more ([12.2](#122-pointers-out-parameters-and-arrays)).
- Positional arguments only. Like compiled code, `extern` functions run inside the V2 process, so
  `call_timeout` doesn't apply to them ([14](#14-project-file-v2toml)).

```v2
extern "sqlite3" as sq {
    const char* sqlite3_libversion(void);
}
print(sq.sqlite3_libversion())    // 3.45.1
```

`extern` is trusted: a wrong declaration can crash the program. See
[chapter 16](#16-security-and-trust).

### 12.1 Structs

Declare a struct in the body as C does; a function that takes or returns one by value takes or
gives a dict with its fields:

```v2
extern "c" as c {
    struct div_t { int quot; int rem; };
    struct div_t div(int numer, int denom);
}
print(c.div(17, 5))               // {"quot": 3, "rem": 2}
```

- A dict passed for a struct must have exactly its fields: a missing or extra key is a
  `ConvertError` that names it. Field types are the parameter types above, structs included.
- A `char name[32]` field is a `str` (at most 31 bytes); any other array field, `int xs[4]`, a
  list of exactly that many items.
- `typedef` works as in C: `typedef struct { int x; int y; } point;`, then `point`. An enum is
  the integer type C gives it (an `int` while its values fit).
- Unions, bitfields and packed or aligned layouts (`__attribute__((packed))`, `#pragma pack`) are
  refused; behind a pointer, a struct V2 doesn't know the fields of is a native pointer as
  before.

### 12.2 Pointers: out-parameters and arrays

For a pointer to a type V2 knows (a number, a pointer, a struct), you can pass a **list**: V2 copies
its items into a C array for the call, and C's values back into the list after it, unless the
pointer is `const`. One item makes an out-parameter, several an array; a dict passed for a pointer
to a struct is updated the same way, and so are lists and dicts passed for pointers inside them (a
list of lists for `int**`). A struct or array held by value inside them (an item of a list for
`point*`, a struct's field) becomes a new dict or list. The C copy lives only during the call: a
pointer into it that C returns or keeps is no good afterwards.

```v2
extern "c" as c {
    long strtol(const char* text, char** end, int base);
}
let end = [null]
print(c.strtol("42 apples", end, 10), end[0])    // 42  apples
```

A pointer C gives you to a type V2 knows is a **typed pointer**: read and write a struct's fields
with `p.field`, and items with `p[i]` (`p[0]` is what it points at). A struct can point at
itself, so `n = n.next` walks a linked list. Reading a `char*` this way, through a field, an item
or a callback's argument, gives a `str` (or `null`).

```v2
extern "c" as c {
    struct lconv { char* decimal_point; char* thousands_sep; };
    struct lconv* localeconv(void);
}
print(c.localeconv().decimal_point)   // .
```

V2 can't check a pointer: reading past the end of what it points at, or through a pointer the
library has freed, can crash the program, as in C. V2 never frees memory C gives it.

### 12.3 Callbacks

A parameter declared as a function pointer takes a V2 function. C calls it with its arguments
converted as for a typed pointer, and gets back its result converted to the declared type:

```v2
extern "c" as c {
    void qsort(int* items, size_t count, size_t size, int (*compare)(const int*, const int*));
}
let xs = [5, 3, 9, 1]
c.qsort(xs, len(xs), 4, (a, b) => a[0] - b[0])
print(xs)                         // [1, 3, 5, 9]
```

- A callback stays valid for the rest of the run, so a library may keep it and call it from a later
  call. V2 makes one C function per V2 function and C signature (two declarations with the same
  types share it), so a library that compares pointers (`remove_listener(f)` after
  `add_listener(f)`) finds it, and reading it back (a struct's field, a list's item, a result) gives
  the V2 function again.
- An error in it can't travel through C: C gets `0` (or NULL), the callback isn't called again
  during that call, and the error is raised when the call returns. The same for `exit(n)`.
- It runs on V2's thread, while V2 is in a call to that library. A call from another thread
  (a library's worker thread, a signal handler) stops the program with a message.

### 12.4 Variadic functions

A declaration ending in `...` takes extra arguments, each converted by its V2 type: an `int` as a
`long long` (so `%lld`), a `float` as a `double`, a `bool` as an `int`, a `str` as a `const char*`,
`null` and native pointers as pointers.

```v2
extern "c" {
    int printf(const char* format, ...);
}
printf("%s has %lld items\n", "cart", 3)
```

### 12.5 Reading a header

`#include` lines in the body read the declarations from C headers, as a C compiler does:

```v2
extern "sqlite3" as sq {
    #include <sqlite3.h>
}
let db = [null]
sq.sqlite3_open(":memory:", db)
sq.sqlite3_exec(db[0], "select 6 * 7", (data, n, values, names) => {
    print(names[0], values[0])    // 6 * 7 42
    return 0
}, null, null)
```

- An `extern` with `#include` needs `as name`: a header declares many names (a system one,
  hundreds), so they go under `name.` rather than into your scope.
- V2 runs the header through the C compiler it uses for `@c` blocks (`cc`, else `gcc` or `clang`,
  [chapter 5](#5-languages)), with the `.v2` file's folder searched for `"local.h"` headers
  (whatever the current folder), and keeps the result until a header changes.
- Every function the headers declare that the library has is bound; one it doesn't have is left
  out. Structs and typedefs come too. A declaration V2 can't read (a macro that only C can
  expand, a union) is skipped; write it out in the body if you need it, where it wins.
- Without a C compiler, the `extern` raises `LibraryError`, which says so.

### Errors

`LibraryError` (library not found — the message lists every place V2 looked — a declared function
not in the library, or a header that can't be read), `ConvertError` (an argument or result doesn't
fit), and a `SyntaxError` for a declaration V2 can't read (in an `extern` with a `#include` or
`#pragma` line, a `LibraryError` when the program reaches it).

---

## 13. Custom languages

Any language can be added as a custom language, declared in a `[lang.<tag>]` table in `v2.toml`
([chapter 14](#14-project-file-v2toml)) or with a `lang` statement in the script
([13.3](#133-declaring-a-language-in-the-script)). Tags are at most 32 lowercase letters, digits and
`_`, starting with a letter; `v2`, `export` and `import` are reserved. Built-in tags and their
aliases can't be redefined: a table named after one configures that built-in language, except `ts`
(and `typescript`), which runs on the js language and is configured in `[lang.js]` ([chapter
14](#14-project-file-v2toml)). A custom language has `run`, a command that runs a file; `build`, a
command that compiles a file into a program ([13.4](#134-build-compile-then-run)); both; or
`adapter`, a program that speaks V2's protocol.

A command is a string or a list of strings. A string is split into words at spaces; `"…"` or
`'…'` keeps what it holds as one word (`run = "'/opt/R 4.4/bin/Rscript' --vanilla {file}"`).
Nothing in it is expanded, and no shell runs it.

### 13.1 `run`: execute a file

A `run` language writes the block to a temporary file and runs a command; its output is printed, or
is the block's value when the block is used as an expression
([4.5](#45-getting-values-out-blocks-as-expressions)).

```toml
# v2.toml
[lang.r]
run = "Rscript {file}"
ext = "R"

[lang.perl]
run = "perl {file}"
ext = "pl"
```

```v2
@r { cat("hello from R\n") }

let version = @perl { print $^V }
print("perl ${version}")

@perl(name: "Ada") { print "hi $ENV{V2_ARG_name}\n" }
```

- `{file}` is replaced with the temporary file's path. That file lives in V2's private temp folder, so a script that looks for
  files next to itself sees that folder: use paths relative to the working directory, or pass
  them in as block args.
- `ext` is the file's extension (default: the tag).
- Block args arrive as environment variables named `V2_ARG_<name>` (lists and dicts as JSON).
  They are never pasted into the code.
- Error output is shown live. A non-zero exit status raises `ExitError`, with the last part
  of the error output in `e.data.stderr`.
- Processes the block starts in the background are stopped when the block finishes.
- `run` languages can't `@export` or `@import` — they run and return output.

### 13.2 `adapter`: full import/export

An `adapter` is a small program that speaks V2's protocol (VEP) — the same protocol the built-in
Python and JavaScript languages use. A language with an adapter supports `@export`, `@import`,
block values and errors, plus whichever extras its adapter declares (module imports, handles,
named arguments, calls back into V2); using an extra it doesn't declare is a clear error.

```toml
[lang.rb]
adapter = "ruby adapters/v2_adapter.rb"   # relative to this v2.toml's folder
```

Relative paths in the command are resolved against the folder of the `v2.toml` that declares them:
the program when it contains a path separator, and a later word when it starts with `./` or `../`,
or when it names a file or folder that exists there (`adapters/v2_adapter.rb`). Options (`-c`) and
words containing `{` are left alone. Custom blocks are scanned by counting braces (4.2), so use the
fence form when the code has unbalanced braces. The protocol is specified in
[INTERNALS.md](https://github.com/SirOxygenFish/v2-language/blob/main/INTERNALS.md), with a
checklist of messages an adapter must handle. V2's own Lua language is such an adapter, in one file
of Lua's standard library alone: `src/adapters/lua.lua` in V2's repository is a complete example to
start from. To test an adapter, run a two-line `.v2` file that uses it, then the conformance kit,
which checks it message by message against the protocol:
`cargo run --example vep_check -- kit.json -- ruby adapters/v2_adapter.rb` in a clone of V2's
repository (`examples/vep_check.rs` says what `kit.json` holds).

### 13.3 Declaring a language in the script

A `lang` statement declares a custom language from V2 code, so a single `.v2` file can bring its
own languages without a `v2.toml`:

```v2
lang r { run: "Rscript {file}", ext: "R" }
lang rb { adapter: "ruby adapters/v2_adapter.rb" }

@r { cat("hello from R\n") }
```

- It takes the keys of a `[lang.<tag>]` table (`run`, `build`, `adapter`, `ext`,
  `startup_timeout`, `call_timeout`), written as a dict's entries, with the same rules. The values are expressions,
  evaluated when the statement runs: `lang r { run: [env("R_HOME") + "/bin/Rscript", "{file}"] }`.
  An unknown key, `adapter` with `run` or `build`, or none of the three, is a `SyntaxError`; a
  bad value is a `ValueError`.
- The language exists from the statement on, so declare languages at the top of the file: a block
  that uses the tag must be reached after it.
- Relative paths in the command are relative to the `.v2` file that holds the statement.
- Each tag can be declared once per run (in `v2.toml` or with one statement), and built-in tags
  can't be declared: configure those in `v2.toml`. `V2_LANG_<TAG>` replaces the program as it does
  for a `v2.toml` language.
- `lang` starts this statement only as `lang NAME {`; anywhere else it is an ordinary name.
- `v2 doctor` doesn't run your script, so it doesn't list these languages.

### 13.4 `build`: compile, then run

A `build` language compiles each block into a program, then runs the program as a `run` language
runs its command ([13.1](#131-run-execute-a-file)): output, block args as `V2_ARG_<name>`,
`ExitError` and `call_timeout` work the same.

```v2
lang cx { build: "cc -x c {file} -o {out}", ext: "c" }

@cx(name: "Ada") {
    #include <stdio.h>
    #include <stdlib.h>
    int main(void) { printf("hi %s\n", getenv("V2_ARG_name")); return 0; }
}
```

- `{file}` is the block's source (`block.<ext>`) and `{out}` the program to make (`prog`), both
  in a fresh build folder that is the command's working directory.
- A block is compiled once, and the program is kept in the build cache
  ([11.5](#115-the-build-cache)) until the block's text, the command or `ext` changes. The
  compiler must be found even when the program is in the cache.
- A failed build raises `BuildError`. Its message is the compiler's first line that says
  `error:` (else its last line), and `block.<ext>:LINE` in the compiler's output is shown as the
  `.v2` file's line; the whole output is in `e.data.output`. A command that ends without making
  an executable `{out}` fails too.
- With both `run` and `build`, a run of the script (`v2 FILE`) uses `run`, and a program
  `v2 build` makes uses `build` ([15.1](#151-building-a-program)).
- `V2_LANG_<TAG>` replaces the program of the command V2 uses: `build`'s when there is no `run`.

---

## 14. Project file: `v2.toml`

V2 looks for `v2.toml` in the script's folder and its parents (`v2 doctor` starts from the current
folder, its links followed, as a run of a script there starts from the script's real folder); the
folder where it is found is the **project root**. Without one, the script's folder is the project
root. One project serves the whole run: a `.v2` file imported from another folder, even one with a
`v2.toml` of its own, uses the script's `v2.toml`, venv and project root. Only a regular file named
`v2.toml` counts (or a link to one): a broken link, a folder or a pipe of that name is passed over,
and the search goes on (`v2 doctor`'s `config file:` line shows which file was used). So is one that
belongs to another user (not you or root, the file or a link to it), which anyone could put in
`/tmp`: `v2 doctor` names it in its notes. Every key is optional, except that a custom language
needs `run`, `build` or `adapter` ([chapter 13](#13-custom-languages)). A built-in language's
`program` replaces the one V2 finds: a `run` language's (`ruby`, `java`, `cs`) is the whole command
and must contain `{file}`; a `py`, `js` or `lua` program is the program and its options, without
`{file}`, as V2 adds its own file. A command is a string split into words (`"…"` and `'…'` group) or
an array of strings; `flags` is always an array. Relative paths are relative to the folder of the
`v2.toml`, and a `venv` or a command's first word that starts with `~` is in your home folder;
nothing else is expanded (`$HOME`: the message says so). In `"…"` a backslash starts an escape
(`"a\new"` holds a line break): write the path with `/`, `"a/new"`, or in single quotes, `'a\new'`,
when a backslash is part of a name.

```toml
[lang.py]
# program = "/usr/bin/python3.12"  # skips auto-detection
startup_timeout = 30              # seconds to wait for its worker to start (default 30; 0 = no limit)
call_timeout    = 0               # seconds per call; 0 = no limit (default). Applies to workers,
                                  # run languages and compiled programs — not to in-process
                                  # compiled functions or extern calls, which can't be interrupted

[lang.rust]
flags = ["-C", "opt-level=3"]

[python]
venv = ".venv"                    # use this virtual environment
```

A call that runs past `call_timeout` raises `TimeoutError`. Only time spent in that language
counts: while it waits on a V2 function or another language it called, its clock stops. For a
language with a worker that stops the worker for the rest of the run, so later uses of the
language raise `LangCrashError`; stopping the worker also stops the processes it started (a
multiprocessing pool). For a request that may hang, use the language's own timeout, which you can retry:
`urlopen(url, timeout=5)`, `fetch(url, { signal: AbortSignal.timeout(5000) })`.

`V2_LANG_PY` wins over `[python] venv` (`v2 doctor` names a venv it leaves unused). Setting both
`[python] venv` and `[lang.py] program` in `v2.toml` is a configuration error: keep one.

`venv` names a virtual environment, a folder with a `pyvenv.cfg` (as `python -m venv` and `uv venv`
make); name another Python's program in `[lang.py] program` instead ([chapter 5](#5-languages)
has conda's way). A venv whose python now runs another Python than the one it was made with
(after an upgrade) can't find its packages, so V2 stops with what to do: make it again. So does
a venv whose Python was moved or removed, naming that Python: put it back, or make the venv again.

`@ts` blocks run on the js language, so they are configured in `[lang.js]`: an `[lang.ts]`
table, or `V2_LANG_TS`, is a configuration error. So is an unknown section or key, or a key that
doesn't apply to that language (such as `flags` in `[lang.py]`). A configuration error stops V2
before anything runs, with exit code 2:

```text
/home/me/proj/v2.toml: config error: unknown key [lang.py] progam (did you mean 'program'?)
```

Settings are applied in this order, later ones winning: built-in defaults → the project's
`v2.toml` → `V2_LANG_<TAG>` environment variables, which set one language's program
(`V2_LANG_PY=/usr/bin/python3.12`). `<TAG>` is the canonical tag in upper case
(`V2_LANG_PY`, not `V2_LANG_PYTHON`); a variable naming an alias, or a tag
that is neither built in nor declared (in `v2.toml` or with a `lang` statement), is ignored.

The old names are configuration errors that name the new ones: an `[engines.<tag>]`
section (now `[lang.<tag>]`), a built-in language's `command` (now `program`), a custom one's
`kind` and `command` (now `run` or `adapter`), and a `V2_ENGINE_<TAG>` variable with a value
(now `V2_LANG_<TAG>`).

A run writes nothing into your project: temporary files go to a private folder in your system's temp
directory, and caches live in `~/.v2/`.

---

## 15. Command line

| Command                        | Does                                                                 |
| ------------------------------ | -------------------------------------------------------------------- |
| `v2 file.v2 [args...]`         | run a script                                                         |
| `v2 check file.v2`             | parse and check the script and every file it `import`s, without running or writing anything; prints the errors, a name used but never declared (a typo) included, which a run reports only when it gets there (a file with a syntax error shows only that one: fix it and check again) |
| `v2 doctor`                    | show every language: found or not, command, version, and where the setting came from |
| `v2 cache clean`               | delete V2's caches (compiled blocks, scripts' programs, Python's compiled adapter, toolchain probe results) |
| `v2 build file.v2`             | compile the script and the V2 files it imports into one program ([15.1](#151-building-a-program)) |
| `v2 build --pack file.v2 -- a` | the same, with the languages it uses in it, after a trial run with the arguments `a` |
| `v2 --version`, `v2 --help`    | (`-h` is `--help` too)                                               |

There are no other flags, and V2 doesn't read a script from standard
input. A first word that is exactly `check`, `doctor`, `cache` or `build` is a command; to run a
script with such a name, write it as a path: `v2 ./doctor`. A script that isn't there, or a folder given as one, is a usage error whose
message says what to do next: the folder V2 looked in, and the file you probably meant
(`did you mean 'hello.v2'?`, or the `hello.v2.txt` your editor saved), or the folder on the way
that isn't there.

| Exit code | Meaning                                                                  |
| --------- | ------------------------------------------------------------------------ |
| `0`       | success                                                                  |
| `1`       | uncaught error, or a `SyntaxError`; `v2 check` found an error; a run in which Python or JavaScript printed an error V2 couldn't raise (from a timer, a thread, a Promise nobody waits for) |
| `2`       | usage or configuration error                                             |
| `3`       | a required language is missing (uncaught `LangNotFoundError`)                 |
| `130`     | interrupted (Ctrl+C or the process was told to stop); `finally` blocks don't run, languages are stopped at once (what their open files still buffer is lost, and `atexit` doesn't run), what was printed is still written. When v2's standard output is the terminal (not a pipe to a pager such as `less`, which looks after the terminal itself), the terminal gets its cursor back and the settings it had when v2 started (a block stopped there may have hidden the cursor or turned echo off). v2 then ends by that signal, as a program without a handler does, so a shell shows 128 + its number (130 for Ctrl+C, 143 for SIGTERM, 129 for SIGHUP) and stops a loop of `v2` runs |
| `141`     | the output's reader (standard output or error) went away (`v2 x.v2 \| head`): the run stops quietly, like Ctrl+C but with nothing more to show |
| `0` for `v2 doctor` | it ran, even when a language isn't ready (`2` for a configuration error): to fail a CI step without Python, test its summary, `v2 doctor \| grep -q '^ready:.* py'` |
| `101`     | internal error in V2 itself (a bug — please report it)                   |

### 15.1 Building a program

`v2 build app.v2` compiles `app.v2` and every V2 file it imports into one executable, `app`, written
next to `app.v2` (replacing a file of that name; a script whose name doesn't end in `.v2` gets
`.bin` added, so `v2 build tool` writes `tool.bin`). `./app a b` then does what `v2 app.v2 a b`
does, on a machine without V2: the same output, the same errors with the same messages and traces,
the same exit codes. Error messages and traces name the source files as they were when you built it,
and quote their lines, which the program carries. `script_dir()` is the folder the program is in (in
an imported file, that folder plus where the file was from the script, `fixtures` or `../lib`), so
files you keep next to the program, in the same folders, are found the same way.

```text
$ v2 build hello.v2
built hello (1 file)
$ ./hello
Hello from V2!
```

It needs a C compiler: the one compiled blocks use (`cc`, else `gcc` or `clang`, or the program in
`[lang.c]` in v2.toml, [chapter 5](#5-languages)). The program runs on Linux, like V2, with a glibc
at least as new as the one you built on.

A program without blocks is plain V2: C and nothing else, a few hundred KB, and it reads no
`v2.toml`.

A program with blocks, an `import` from blocks or packages, `extern`, a `lang` statement or
`has_lang` carries V2's runtime. Its V2 code is compiled like any built program's, and its blocks
and imports run as they do under `v2 app.v2`: `v2 build` writes a copy of the `v2` that built it,
with the program's compiled code and its source files after it (about 8 MB more), and that copy
runs the blocks. So for such a program:

- The languages of its blocks must be installed where it runs, as for a script: Python for `@py`,
  Node.js for `@js`. One that isn't there is the same `LangNotFoundError` (exit 3). `--pack`,
  below, puts them in the program instead.
- Compiled blocks (`@c`, `@cpp`, `@rust`, `@zig`, `@go`) and the blocks of `build:` languages
  are compiled by `v2 build` and carried in the program, which needs no compiler where it runs. A
  language with both `run:` and `build:` is compiled here: `v2 app.v2` runs it with `run:`. The
  headers an `extern` reads with `#include` are read by `v2 build` too.
- A compiled language whose compiler `v2 build` doesn't find isn't built: `has_lang` is `false`
  for it, and its blocks raise the `LangNotFoundError` a run raises there. For a language that
  was built, `has_lang` is `true`.
- It reads the `v2.toml` in its own folder, or above it, as a script there would: a
  `[lang.<tag>]` table its blocks use must be there too, a `build:` one included.
- Every argument is the program's: `./app --version` gives `args()` `["--version"]`.
- It may let go of other languages' objects at other times than a run: in another order where a
  scope or a statement ends, and a cycle (a function that keeps the variables that keep it) when
  its own collector gets to it, which may be when the program ends. So a Python `__del__` may run
  at another time, as on PyPy: close files and connections yourself rather than wait for that.

Blocks of every language build: as a statement or as a value, with args, `@export` and
`@import`, with what they give back (handles too), functions passed in and errors, all as in a
run. So do `import … from` blocks and packages, `extern`, `has_lang`, and a `lang` statement
whose values are written out (`"Rscript {file}"`, not `env("R") + …`). A block that doesn't
compile, or an `extern` whose headers can't be read, stops `v2 build` with the error a run
raises there, even where the program would never get to. `parallel()`, Ctrl+C and the order of
what blocks and V2 print are as in a run. These don't build: a `lang` statement whose values V2
code computes, and a second `lang` statement for a tag that one of them gives `build:`. `v2 build`
stops at the first, and says where:

```text
app.v2:4:15: v2 build can't build a lang statement's value that isn't a literal: run the script with v2 app.v2
```

`v2 build --pack app.v2` puts the languages in the program too, so it runs on a machine that has
none of them:

```text
$ v2 build --pack app.v2 -- prices.csv
v2: trial run: what the script's languages use now goes into the program
total: 5.5
built app (1 file)
packed:
  py       112 files, 9.4 MB (/usr/bin/python3, 3.14.10)
  project  helper.py, 1 KB
not packed:
  project  prices.csv: an argument of the trial run
app.packlist: 114 lines added
```

To see what the languages need, it runs the program once, on your terminal, with the arguments
after `--`. That is a real run: what the script writes, sends or deletes, it does. Each file a
language used in it is packed: the language's program and libraries, the parts of its standard
library and the packages it loaded, and your own files in the project folder (`helper.py`,
`node_modules`, a venv, a library `extern` loads). The project folder is the one `v2.toml` is in,
else the script's. The program is packed when the run ends with exit code 0 or you end it with
Ctrl+C (a server); after any other end nothing is built.

- Only what its trial runs used is there. Give them arguments that reach every block; a module the
  program needs later and doesn't have is an error whose hint says so.
- When one run can't reach everything, build again with other arguments: each trial run adds the
  files it used to a list beside the script, `app.packlist`, and the program gets all that the list
  names, a language that only an earlier run started too. To start again, delete the list.
- The list is plain text, one path a line, and V2 only adds to its end. You can add lines yourself, a
  path from the list's folder or an absolute one (`data/b.json`; `templates`, a folder with all in
  it, without `__pycache__`; `templates/.`, only the folder), and take lines out (one comes back when
  a trial run uses the file). `[py] /usr/bin/python3` starts the lines of a language, `[project]`
  those of none, as do the lines at the top. A line that starts with `#` is a comment; write a name
  that starts with `#` or `[` as `./[id].js`.
- What a line names goes in, also an argument of the run or a file that the run wrote. A line whose
  file isn't there any more is listed under `not packed:`. Lines of a program that the language
  doesn't run on now, as after a change from CPython to PyPy, don't count.
- A language that this run didn't start is packed from the list alone. If one of its files is gone
  (after an update of Python, say), or the list has none of the program it runs on now, nothing is
  built, and the message says so: run it once with arguments that reach that language.
- `--pack=py` or `--pack=py,js` packs only those languages; the others must be on the machine. PyPy
  as `@py`, or LuaJIT as a language of your own, is packed like any other: they compile while the
  program runs. What `v2 build` compiles (`@c`, `@rust`, …) is in the program already.
- Read the `packed:` list before you give the program to someone: a file with a password that a
  block read is in it. It names your project's files, those that a link in the project leads to, and
  those in the folder of a language installed outside the system's folders (a folder in them with
  its number of files); files of `/usr`, `/opt` and the like are only counted.
- Not packed unless `app.packlist` names them, and listed under `not packed:`: files and folders
  given as arguments, files the run wrote, files from elsewhere on your computer (`/etc` and `/run` aren't listed), system libraries
  that `extern` or compiled blocks load, and other programs your blocks or `exec()` start, such as
  `git`. Those must be on the machine; so must `python3` when a block starts it by that name:
  start `sys.executable` (`process.execPath` in Node), which is the packed one.
- A program that a packed language starts finds the packed libraries first (`LD_LIBRARY_PATH`).
  One of the machine's own that fails with them runs with `env -u LD_LIBRARY_PATH git …`.
- Environment variables aren't packed: a module the trial run found through `PYTHONPATH` or
  `NODE_PATH` isn't found.
- `packed:` gives the size of the files themselves. In the program they are compressed, to about
  half: on my computer a program with Python is 13 MB, one with Node.js 64 MB.
- The first start unpacks them to `~/.v2/cache/packed` (without a home folder, every start unpacks
  them to a temp folder), and each build of a program has a copy of its own there.
  You can delete that folder, as `v2 cache clean` does: the next start makes the copy again.
- The copy of the project folder is the blocks' folder: `require("./x.js")` and imports find your
  files there, and traces name them there. A block opens a packed data file from its own folder
  (`os.path.dirname(__file__)` in Python, `__dirname` in Node.js): a path from the working directory
  or from `script_dir()`, which is still the program's own folder, doesn't lead to it. The `v2.toml`
  of the build is packed, and the machine's isn't read; `V2_LANG_PY` still names another Python.
- The machine needs a glibc at least as new as the one you built on. A language that looks for
  its packages at a fixed place doesn't find the packed ones: Lua's in `/usr/share/lua`, Perl's
  modules, or a Python package installed with `pip install -e` from outside the project. Keep
  those in the project folder.

A program without blocks starts in under a millisecond, and runs plain V2 as fast as
`v2 app.v2` does from its second run (which runs such a program, ["Is it fast?"](#faq)), and
faster than its first run: from about 1.2 times as fast on strings to 45 times on loops of
arithmetic, whose functions and loops run as C on plain numbers. Building takes under a second
the first time, when V2 compiles its runtime for your C compiler (kept in `~/.v2/cache/build`),
then a fraction of a second for a small script and a few seconds for 8,000 lines (the C is
compiled in pieces, one per core: 3 to 5 seconds on my 16 cores). `v2 build` itself exits 0 when it built the program, 1 for a
syntax error or something it can't build, 2 for a usage or configuration error, 3 when it finds no
C compiler, and 101 when the C compiler refuses the code V2 made from
your program: that is a bug in V2 (the compiler's messages are shown), so please report it. A C
compiler that runs out of memory on a very big script is no bug (exit 1): split the script into
files.

---

## 16. Security and trust

- **Running a `.v2` file runs all the code in it** — every block, in every language, with your
  user rights. V2 has no sandbox. Only run scripts you trust.
- `v2 check file.v2` only parses and checks the code; it runs nothing. `v2 doctor`, by contrast,
  runs toolchain commands — including ones a project's `v2.toml` configures — so don't run it on a
  project you don't trust.
- A run trusts some files near the script as much as the script itself: the nearest `v2.toml` in
  the script's folder or a folder above it (it can name the programs that run the blocks;
  `v2 doctor`'s `config file:` line names it; another user's is passed over), the modules Python
  imports from the script's folder, the folders of the `.v2` files it imports and the project
  root, and the `node_modules` and `package.json` that Node finds in those folders and the ones
  above. Apart from `v2.toml`, V2 doesn't check who owns them, so don't keep or run scripts under
  a folder other users can write to, such as `/tmp`: keep projects under your user folder.
- When V2 searches `PATH` for toolchains or `exec` programs it skips relative entries like `.`,
  so a project folder can't slip in its own fake `python` or `gcc`.
- Processes started by `exec`, run-language blocks and compiled programs (and everything they start)
  are stopped when the call or block finishes or times out; processes started from Python or
  JavaScript code are stopped when V2 exits. One that detaches itself (`start_new_session`,
  `detached: true`, a daemon) lives on. If V2 itself is killed with SIGKILL (`kill -9`, the
  out-of-memory killer, `timeout -s KILL`), it can't stop anything: its workers and the programs
  `exec` started end with it, but what those started (a `sleep` under `sh -c`, Python's
  `subprocess`) keeps running.
- `extern` and compiled blocks run native code inside the V2 process. A mistake there can crash
  the program or corrupt memory; V2 checks the values it converts, but cannot check what native
  code does.
- Compiled-block caches live in your user folder, not in the project, so a downloaded project
  cannot ship a pre-built library that V2 would load.
- Languages inherit your environment variables and working directory.
- V2 never pastes V2 values into foreign source code; block args and call arguments are always
  passed as data.

---

## 17. Cookbook

### 17.1 The full tour

`math_ops.py`, next to the script:

```python
def bonus(x):
    return x * 3 + 7
```

`main.v2`:

```v2
import { bonus } from py.math_ops            // a local Python file
import { mean } from py.statistics           // Python's standard library

print(bonus(5))                              // 22
print(mean([10, 20, 30]))                    // 20

@py {
    from math_ops import bonus
    def py_bonus(x):
        return bonus(x)
    @export { py_bonus }
}

@py calculations {
    def py_square(x):
        return x * x
    @export { py_square }
}

import { py_bonus } from @py                 // all @py blocks
import { py_square } from calculations       // by label
import { py_square as square } from @py.calculations    // exact

@js {
    @import { py_bonus } from @py
    function js_bonus_twice(x) {
        return py_bonus(x) * 2;
    }
    @export { js_bonus_twice }
}

@js reports {
    @import { py_bonus } from @py
    @import { py_square } from @py.calculations
    function js_combo(x) {
        return py_bonus(x) + py_square(x);
    }
    @export { js_combo }
}

import { js_bonus_twice } from @js
import { js_combo } from reports

print(js_bonus_twice(5))     // 44
print(js_combo(5))           // 47
```

### 17.2 A spreadsheet through a pandas handle

```v2
import py.pandas as pd

let df = pd.read_csv("sales.csv")
let by_region = df.groupby("region")["revenue"].sum()
for region, total in to_data(by_region) {    // to_dict() -> V2 dict
    print("${region}: ${total:.2f}")
}
```

### 17.3 A hot loop in Rust

```v2
@rust sim {
    fn monte_carlo_pi(samples: u64) -> f64 {
        let mut inside = 0u64;
        let mut x: u64 = 12345;
        for _ in 0..samples {
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            let a = (x % 10000) as f64 / 10000.0;
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            let b = (x % 10000) as f64 / 10000.0;
            if a * a + b * b <= 1.0 { inside += 1; }
        }
        4.0 * inside as f64 / samples as f64
    }
    @export { monte_carlo_pi }
}
import { monte_carlo_pi } from sim
print(monte_carlo_pi(10_000_000))
```

### 17.4 An npm package

```v2
import js.slugify as slugify                 // after `npm install slugify`; the package is a function
print(slugify("Hello World from V2"))        // Hello-World-from-V2

import { kebabCase } from js.lodash          // after `npm install lodash`
print(kebabCase("Hello World"))              // hello-world
```

### 17.5 Python calling back into V2

```v2
func progress(done, total) {
    print("${done}/${total}")
}

@py worker {
    @import { progress } from v2
    def process(items):
        for i, item in enumerate(items, 1):
            progress(i, len(items))
        return len(items)
    @export { process }
}
import { process } from worker
process(["a", "b", "c"])
```

### 17.6 An HTTP server in a JavaScript block

JavaScript serves only while V2 waits on it ([8.4](#84-rules)), so `serve` returns a Promise
that resolves when the server stops; until then its handlers can call V2. Nothing else in the
script runs meanwhile, so a client in the same script can't reach it: try it with
`curl "http://127.0.0.1:8181/?name=Ada"`, and stop it with `curl http://127.0.0.1:8181/stop`.

```v2
func greet(name) {
    return "hello, ${name}"
}

@js web {
    @import { greet } from v2
    const http = require("http")
    function serve(port) {
        return new Promise((resolve) => {
            const server = http.createServer((req, res) => {
                const url = new URL(req.url, "http://127.0.0.1")
                if (url.pathname === "/stop") {
                    res.end("stopping\n")
                    server.close(() => resolve("stopped"))
                    return
                }
                res.end(greet(url.searchParams.get("name") ?? "world") + "\n")
            })
            server.listen(port, "127.0.0.1", () => console.log(`listening on http://127.0.0.1:${port}`))
        })
    }
    @export { serve }
}
import { serve } from web
print(serve(8181))                           // after /stop: stopped
```

---

## 18. Appendix

### Grammar summary

```text
program     = { statement }                   (a statement ends at a line end or ";", 3.1)
statement   = let | const | assign | if | while | for | "break" | "continue"
            | return | throw | try | func | import | extern
            | lang | block | call
call        = an expr whose last step is a call: f(), a.b(), x?.y()
              (parentheses may surround a call or a block; any other expression is not a
              statement, 3.1)
let         = "let" NAME [ "=" expr ]
const       = "const" NAME "=" expr
assign      = target ( "=" | "+=" | "-=" | "*=" | "/=" | "%=" ) expr
target      = NAME | expr "." NAME | expr "[" expr "]"     (never through "?.")
if          = "if" expr body { "elif" expr body } [ "else" body ]
while       = "while" expr body
for         = "for" ( for_head | "(" for_head ")" ) body
for_head    = NAME [ "," NAME ] "in" expr | NAME "in" expr ".." expr
func        = "func" NAME "(" params ")" body
params      = [ param { "," param } [ "," ] ]      param = NAME [ "=" expr ] | "..." NAME
return      = "return" [ expr ]
throw       = "throw" expr
try         = "try" body [ "catch" [ NAME | "(" NAME ")" ] body ] [ "finally" body ]
              (with a catch, a finally or both)
import      = "import" ( STRING "as" NAME | "{" items "}" "from" selector | package "as" NAME )
              (inside a block, its own line "@import" "{" items "}" "from" selector imports;
              "@import" in V2 code is a SyntaxError)
items       = item { "," item } [ "," ]           item = ( NAME | STRING ) [ "as" NAME ]
selector    = "@" TAG [ "." NAME ] | NAME | package | "v2"
package     = LANG "." segment { "." segment }     segment = NAME | STRING
extern      = "extern" STRING [ "as" NAME ] "{" C-declarations "}"
lang        = "lang" NAME "{" [ entry { "," entry } [ "," ] ] "}"     entry = NAME ":" expr
              (NAME: run, build, adapter, ext, startup_timeout, call_timeout; run, build, or
              both, or adapter alone; "lang" starts it only as "lang" NAME "{", elsewhere it is a name)
block       = "@" TAG [ NAME ] [ "(" [ block_arg { "," block_arg } [ "," ] ] ")" ]
              ( "{" raw "}" | fence raw fence )
block_arg   = NAME [ ":" expr ]
body        = "{" { statement } "}"           (the "{" on the same line as its header)
expr        = block | ternary                 (a block used as a value must be an action block)
ternary     = the operator table in 3.4 over primaries: literals (a string with ${…} too), NAME,
              "(" expr ")", list, dict and lambda — so a block used as an operand, or followed by
              a postfix, needs parentheses; comparisons and equality don't chain
lambda      = ( NAME | "(" params ")" ) "=>" ( body | expr )
              (a "(" is a parameter list only when "=>" follows its ")"; "=>" "{" is always a
              body)
```

### Keywords

`let` `const` `func` `return` `if` `elif` `else` `while` `for` `in` `not` `break`
`continue` `try` `catch` `finally` `throw` `import` `as` `from` `extern` `true` `false` `null`

Keywords may still be used after a `.` (`h.from`, `result.in`) and, quoted, in import lists.
`lang` is no keyword: it starts a statement only as `lang NAME {` (13.3), and is a name anywhere
else.

### Known limitations

- **Linux on 64-bit Intel/AMD (x86-64) only:** a ready-made download exists, and V2 doesn't build
  for ARM or other CPUs. v0.1.0-alpha.2 was the last build for Windows and macOS.
- **Values cross between languages as copies** (numbers, strings, lists, dicts) or as handles to
  the foreign object; one value can be at most 64 MiB, and a list or dict nest at most 256 deep
  (deeper parts of a value from Python, JavaScript or Lua arrive as handles). `to_data` of a DataFrame
  or array clearly too big is refused at once, from a sample of it; one just over the limit is
  converted first, which takes time and memory: convert a slice (`to_data(df.head(1000))`), or
  keep it in its block and write it to a file (`df.to_parquet(path)`).
  V2's integers are 64-bit: a bigger Python or JavaScript integer arrives as a handle, so do big
  number math inside the block. In JavaScript, a V2 integer from ±2⁵³ on is a `BigInt` (`x + 1`
  fails there: write `x + 1n`), a whole number comes back as an integer (`2.0` as `2`), and dict
  keys that look like numbers come back first, as JavaScript orders them. A handle works only in its own language: `to_data(h)` makes plain
  data that any language takes. Operators don't work on handles (call a method, or do it in the
  block), a handle is always true, and `==` on two handles means the same object; a handle is
  never equal to a number or a string, so a `Decimal` from a database is never `== 0`: compare
  in its block, `@py(amount) { amount == 0 }`.
- **A V2 function given to Python or JavaScript** can be called only while V2 is in a call to that
  language, on its main thread: not from another thread, nor from a timer or an event that fires
  while V2 runs its own code ([8.4](#84-rules) says what to do instead).
- **JavaScript's event loop runs only while V2 is in a call to JavaScript:** a server, timer or
  socket in a `@js` block waits in between. Output a Python or JavaScript thread prints in between
  shows at the next call, or when the program ends. What still runs or waits when the script ends
  gets at most a second more (longer on a busy computer, [8.4](#84-rules)), then is stopped.
- **A block's functions and classes can't go to another process** that `multiprocessing` starts with
  spawn or forkserver (the default from Python 3.14): a `Pool` using them hangs (press Ctrl+C). Put
  them in a `.py` file next to the script ([Python](#python--py)).
- **Each block has its own variables**, also in JavaScript: share them with `@export`. Each `@js`
  block is a JavaScript realm of its own, so a list or dict from V2 isn't `instanceof Array` or
  `Object` there, nor a V2 error `instanceof Error`: test with `Array.isArray(x)` and `e.type`.
- **Blocks can't read standard input:** V2's `input()` owns it. Read the input in V2 and pass it
  in.
- **Programs a block starts print to standard error**, not standard output (`subprocess.run`,
  `os.system`, `child_process`, Lua's `os.execute`), so `v2 x.v2 > out.txt` doesn't catch what they print. Capture
  their output in the block and print it, or run them with V2's own `exec(["git", "status"])`,
  which returns `{code, stdout, stderr}`.
- **Output from blocks is text:** bytes that aren't UTF-8 come out as U+FFFD, so write binary data
  to a file.
- **Calls between languages nest at most 64 deep.**
- **`v2 check` runs nothing:** language tags, packages and the code inside blocks are checked when
  the script runs.
- **Ctrl+C and `exit(n)` stop at once:** `finally` blocks don't run, in any language. After
  `exit(n)` Python and Node.js run their exit handlers (`atexit`, `process.on("exit")`) and
  Python's open files are flushed; a JavaScript stream's writes still pending when `exit(n)` runs
  inside a call from JavaScript are lost, as with `process.exit()`: use `fs.writeFileSync` or
  `appendFileSync` there, or end the stream and await it before calling V2. Ctrl+C,
  or a kill such as `docker stop`, stops them on the spot: what an open file still buffers is
  lost and `atexit` doesn't run, so close files as you go (`with open(...)` in each call).
- **An error V2 can't raise in your program** (from a JavaScript timer, a Promise nobody waits
  for, a Python thread) is printed, and the run then ends with exit code 1, not 0.
- **No REPL, no package manager of its own, no editor plugins.**
- **V2 is young:** syntax and behavior may still change before 1.0.

### Troubleshooting

**An `if` that compares what `input()` gave with a number is never true.** `input()` gives text,
and values of different types are never equal: `"7" == 7` is `false`. Compare `int(answer) == 7`,
or `answer == "7"`.

**`command not found` for `v2`.** Open a new terminal: the PATH change reaches only terminals opened
after the install. Still not found? Check that the folder is on your PATH (`echo $PATH`), or run V2
by its full path (`~/.v2/bin/v2`). Changed your shell (to zsh or fish) after installing? Run the
install command again in a new terminal of that shell, once it is your login shell (after `chsh`,
log out and in first): it sets up the shell that `$SHELL` names.

**`LangNotFoundError: language 'py' (Python) not found`** (or `'js'`, Node.js). Install it with the
command the message shows, open a new terminal, and run `v2 doctor`. For Node.js, the steps are
in the next entry: distributions' own packages are often too old.

**`... is too old: found 3.9.2, V2 needs 3.10+`.** Some distributions' `python3` is older (3.9 on
Debian 11 and RHEL 9): install a newer one (a `python3.11` package, or
[python.org](https://www.python.org/downloads/)) and name it in a `v2.toml` (below). For Node.js,
Linux distributions often ship older versions than 22.13 (`apt install nodejs` gives 18 on Ubuntu
24.04): get Node.js 22 or newer from [nodejs.org](https://nodejs.org/en/download). One way there:
its Linux `.tar.xz`, checked and unpacked into `/opt`, from a terminal (leave out `sudo` if you
are root):

```bash
sudo apt install curl xz-utils
curl -fsSLO https://nodejs.org/dist/latest-v22.x/SHASUMS256.txt
f=$(grep -o 'node-v22[^ ]*-linux-x64.tar.xz' SHASUMS256.txt) && echo "$f"
curl -fsSLO "https://nodejs.org/dist/latest-v22.x/$f"
grep " $f\$" SHASUMS256.txt | sha256sum -c -
sudo tar -xf "$f" -C /opt
```

Then put its `bin` folder (the name `echo` showed, without `.tar.xz`) on PATH in your
shell's startup files (bash: `echo 'export PATH="/opt/node-v22.21.0-linux-x64/bin:$PATH"' |
tee -a ~/.bashrc ~/.profile`, with the version you unpacked; zsh: `~/.zshenv`; fish:
`fish_add_path /opt/node-v22.21.0-linux-x64/bin`), then a new terminal. Or, whatever the shell,
name it in a `v2.toml` next to your script (a section's name on a line of its own, its keys below):

```toml
[lang.js]
program = "/opt/node-v22.21.0-linux-x64/bin/node"
```

nvm, which the site also offers, sets up interactive shells only. `v2 doctor` shows which version
V2 found, and where.

**`ImportError: No module named 'numpy'`** (or `Cannot find module 'lodash'`). Install the package:
[README.md, "Python and npm packages"](README.md#python-and-npm-packages).

**`NameError: name 'x' is not defined` from a block** (Python), or `x is not defined`
(JavaScript). Blocks don't see V2's variables: pass `x` in, `@py(x) { ... }`.

**`SyntaxError: file is not valid UTF-8`.** Save the file as UTF-8 (an editor's "save with
encoding", or `iconv -f latin1 -t utf-8 old.v2 > new.v2`).

**Non-ASCII text comes out wrong, or `input()` says `input line 1 is not valid UTF-8`.** V2's
standard input, output and error are UTF-8, and V2 and its blocks read and write UTF-8 whatever
`LANG` says, so a program that runs v2 reads and sends UTF-8 (in Python, `encoding="utf-8"`): use
a UTF-8 locale (`C.UTF-8`, `de_DE.UTF-8`), or convert with `iconv`.

**`UnicodeDecodeError` when a `@py` block reads a file that plain Python reads.** Blocks run in
Python's UTF-8 mode, so `open()` reads UTF-8 unless told otherwise: for an Excel CSV, pass the
code page of the Windows that saved it, `open(path, encoding="cp1252")` for Western European
text (`cp1250` Central European, `cp1251` Cyrillic, `cp1254` Turkish, `cp1255` Hebrew, `cp1256`
Arabic, `gbk` Chinese, `cp932` or `euc-jp` Japanese).

**`cannot find 'hello.v2'`.** Your terminal is in another folder: `cd` to the folder with the file,
or give its full path. The message says where V2 looked and which `.v2` files are there.

**`unexpected character U+00A0 (a no-break space)`, `'“' (a curly quote)`.** Code copied from a
web page or a chat can bring characters that look like spaces or quotes: retype them.

**`v2 doctor` says node `needs libatomic.so.1`.** Node.js's own Linux download needs a library
that minimal systems lack: `sudo apt install libatomic1`. On such a system (a container, a fresh
WSL distro) you may be root without `sudo`: leave it out; unpacking Node.js's `.tar.xz` also needs
`apt install xz-utils`.

**`v2` works in a terminal but not in cron or `ssh host v2 ...`.** Those may not read your shell's
startup files: use the full path, `~/.v2/bin/v2`. A Python or Node.js that your startup files put
on PATH isn't found there either: name it in a `v2.toml` as in the entry on Node.js above
(`program = "/opt/node/bin/node"` on the line under `[lang.js]`), or with `V2_LANG_JS`.

**`v2: Permission denied`, or the installer says a folder "doesn't let programs run".** That
folder's file system is mounted `noexec`, as servers often have it: install into another folder
with `V2_INSTALL_DIR`.

**`Fatal process out of memory`, `memory allocation of … bytes failed`, or
`left V2 a smaller stack`.** A memory limit is set for this shell (`ulimit -v`, common on shared
servers). Plain scripts need little, but deep recursion needs about 300 MB, and `@js` blocks about
1.2 GB, as Node.js reserves that much when it starts. Raise the limit (`ulimit -v unlimited`, where
that's allowed) or ask the server's admin.

**A script hangs.** Press Ctrl+C: V2 stops it, and its Python and Node.js workers, with exit
code 130 (v2 ends by the signal, as other programs do, so a shell loop of
`v2` runs stops too; `kill` shows 143).

### FAQ

**Do I need Python or Node.js?** Only for the blocks and packages of that language. `v2 doctor`
says what's ready.

**Which Python and Node.js does V2 use?** The first suitable `python3`, `python` and `node` on your
PATH, unless a `v2.toml` says otherwise; `v2 doctor`, run in the
script's folder, shows them. To pick one, put a `v2.toml` in your
project folder ([chapter 14](#14-project-file-v2toml)),
each section's name on a line of its own, its keys on the lines below it:

```toml
[python]
venv = ".venv"                              # a virtual environment, or else:

[lang.py]
program = "/usr/bin/python3.12"
```

(one of the two: a venv and a program for Python together are an error).
The variable `V2_LANG_PY` (or `V2_LANG_JS`) set to a
program's path does the same while it is set: `export V2_LANG_PY=/usr/bin/python3.12`
(`unset V2_LANG_PY` ends it). A portable Python works the same way.

V2 doesn't read `.python-version`, `.nvmrc` or `.tool-versions`. A version manager's shim on PATH
(pyenv, asdf, fnm) picks the version for the folder you run `v2` from, not the script's folder:
run `v2` from the project folder, or pin the program in `v2.toml`; `v2 doctor`'s COMMAND column
shows the shim, and VERSION the version it picks there.

**Does V2 run in WSL?** Yes: install it inside WSL as on any Linux.

**Do TypeScript blocks check my types?** No: `@ts` blocks run on Node.js with the types removed, so
`add("2", 3)` runs. Run `tsc` yourself for checking. Only TypeScript whose types can simply be
removed runs: not decorators, nor `enum` and a few others that [TypeScript](#typescript--ts) lists,
with what to write instead. How `.ts` files import each other, and what to do with `.tsx` and `.jsx`
files, is in [chapter 7](#7-importing-foreign-packages).

**Does V2 leave files around?** No. Temporary files go to a private folder in your temp directory
and are removed when V2 exits (if V2 was killed, a later script that runs a block removes them);
caches live in `~/.v2/cache`. A run writes nothing to your project; `v2 build` puts the program, and
with `--pack` its `.packlist`, next to the script.

**Is a `.v2` file safe to run?** Like any script, it runs with your rights, every block in every
language: only run scripts you trust ([chapter 16](#16-security-and-trust)). A run trusts some files
near the script as much (chapter 16 lists them), so don't keep or run scripts under a folder that
other users can write to, such as `/tmp`.

**Is it fast?** Yes: faster than Python on most code, and near C on number code. A script without
blocks (no block, `import` from a block or package, `extern`, `lang` statement or `has_lang` in it
or the files it imports) runs as a built program from its second run on. After a run that took more
than about 50 ms, V2 builds it in the background with your system's C compiler (`cc`, `gcc` or
`clang`), as `v2 build` would, and keeps the program in `~/.v2/cache/run`; from then on `v2 app.v2`
starts that program instead, while the script and the files it imports stay as they are (after a
change, the script runs once more and V2 builds it again). It does what the script does, with the
same output, errors and exit codes; in it, a function or loop that works only on numbers (ints,
floats, bools) runs as C on plain numbers. Scripts with blocks, a script's first run, and every
script on a system with no C compiler run on V2's interpreter, which compiles your functions and
loops to machine code as they first run. Only the speed changes: where V2 would raise an error, the
compiled code steps aside and V2 runs that part as before. On my machine, number code runs near C's
speed (loops in about 1.2 times C's time, `fib(32)`'s calls in 9 ms against C's 2.5) and 17 to 190
times as fast as Python 3.14 (`fib(32)`: 160 ms), and text, dicts, lists, calls, strings and errors
1.1 to 6.5 times as fast; reading and writing JSON is about 1.4 times slower than Python's. Node 24
is 3 to 6 times slower on number code and slower on lists and errors, and 1.5 to 3.7 times faster on
calls, dicts, strings, text and JSON. On the interpreter, number code is 1.3 to 7 times as fast as
Python and the rest from 1.7 times slower to 2.5 times faster: a heavy number loop in a script with
blocks is faster in a compiled block (`@c`, `@zig`, `@rust`), called once with the whole input. A
program runs on one core; `parallel` ([3.11](#311-builtins)) spreads a list's items over all of
them. Each call from one language to another takes about 10 microseconds (a call into a compiled
block, far less): pass a whole list to one call rather than calling once per item. Each run of a
`@js` block without `@export` also makes a new JavaScript realm, about 0.4 ms (a `@py` one takes
about 0.025 ms): in a loop, export a function from a `@js` block and call it, or pass the whole list
in once, `@js(xs) { xs.map(x => x * 2) }`. Each line a block prints crosses over to V2 too (a Python
block prints about a hundred thousand lines a second): for a lot of output, build the text in the
block and print it once, or return it.

**Can blocks use async JavaScript?** Yes: a function that returns a Promise (an `async` function),
or a block whose value is a Promise, is awaited, and you get its result; a rejection is an error you
can catch. A block can't use `await` at its top level: end it with a Promise, or export an `async`
function. One exception: while JavaScript is itself waiting on V2, as when it calls a V2 function
from a route handler or a callback, that V2 function can't wait on async JavaScript; write such
handlers in JavaScript, and call V2 for the parts that don't wait. Calls from a block into another
language run one after another, also in a `Promise.all`: keep the concurrent part in one language
([8.4](#84-rules)). An HTTP server in a block serves only while V2 waits on it: [the cookbook has
one](#176-an-http-server-in-a-javascript-block).

**How do I catch a V2 error in Python or JavaScript?** It arrives as a `V2Error`
(`except Exception as e`, `catch (e)`): `e.type` is its V2 type (`"ValueError"`), `e.message` its
text. Uncaught, it goes back to V2 as it was.

**What is `VEP/1` in `v2 --version`?** The version of the protocol V2 speaks with its Python and
Node.js workers, and with the adapters of other languages (13.2).

**Can I use another language, like Lua, R or the shell?** `@lua` is a full language, like `@py`
([Lua](#lua--lua)). `@ruby`, `@java` and `@cs` work when that language is installed: the block runs as a script, and what it
prints is its value. Any other language, a shell included, is one line at the top of the script (or a table
in `v2.toml`):

```
lang sh { run: "bash {file}" }
let n = @sh { ls | wc -l }
```

Its block args arrive as `V2_ARG_<name>` environment variables. To `@export` and `@import` with
another language, it needs a small adapter program: [chapter 13](#13-custom-languages).

**Is there editor support?** Not yet: `.v2` files are plain text in any editor.
