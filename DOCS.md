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
import mean from py.statistics

// A Python block that defines functions for the rest of the file.
@py stats {
    def spread(xs):
        return max(xs) - min(xs)
    @export spread
}

// A JavaScript block for the hot path: its function is called like any other.
@js fast {
    function sumSquares(n) {
        let s = 0
        for (let i = 1; i <= n; i++) s += i * i
        return s
    }
    @export sumSquares
}

import spread from stats
import sumSquares from fast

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

[README.md](README.md#install) has the one-line command, and how to build V2 from source. The program
is called `v2`. The ready-made one needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 or
later); on an older system, build from source. Each language you embed needs its own
toolchain ([chapter 5](#5-languages)): `v2 doctor` shows what V2 finds.

#### What the install script does, and its settings

It downloads from this repository's
[Releases](https://github.com/SirOxygenFish/v2-language/releases), checks the file's SHA-256, makes
sure the new `v2` runs on your computer before it replaces anything, puts its folder on your PATH in
your shell's startup files (it says which), and tells you if another `v2` comes first. Running it
again updates V2 (with the same `V2_INSTALL_DIR`, if you used one). Settings:

| Setting               | Does                                                          |
| --------------------- | ------------------------------------------------------------- |
| `V2_INSTALL_DIR`      | install into this folder instead                              |
| `V2_NO_MODIFY_PATH=1` | leave PATH alone (`true` and `yes` work too)                  |
| `V2_VERSION`          | install another release, such as `v0.2.0` (not with `V2_ARCHIVE`) |
| `V2_ARCHIVE`          | install from a file you downloaded (a `.sha256` file next to it is checked) |

With the one-liner, a setting goes after the pipe, where `sh` sees it:
`curl -fsSL https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh | V2_INSTALL_DIR=~/bin sh`.
Without `curl`, `wget -qO-` and the same address does. From files you downloaded (the archive, its
`.sha256`, and
[install.sh](https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh), in one
folder):

```bash
V2_ARCHIVE=v2-x86_64-unknown-linux-gnu.tar.gz sh install.sh
```

Or without the script: unpack `v2-x86_64-unknown-linux-gnu.tar.gz` and put `v2` in a folder that is
on your PATH. README.md and this file are in the archive too.

#### Uninstall

1. Delete the folder `.v2` in your home folder: it holds V2's caches, and V2 itself unless you
   installed with `V2_INSTALL_DIR` (then delete `v2` from that folder too) or built it from source
   (then run `cargo uninstall v2`).
2. Take it off your PATH: in each startup file the script changed
   (`grep -ls 'added by install.sh' ~/.bashrc ~/.profile ~/.bash_profile ~/.zshenv $ZDOTDIR/.zshenv`
   lists them), delete the line `# V2 (added by install.sh)` and the line under it; with fish,
   delete `~/.config/fish/conf.d/v2.fish`.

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
v2 0.3.2 (VEP/1), linux x86_64
ready: py, js, ts, c, cpp, rust, ...
```

A language that isn't found, or is too old, gets a note that says what installs it (except `ruby`,
`java` and `cs`), and the last lines say what that means for your scripts:

```text
notes:
  js: not found; install: https://nodejs.org/en/download (distro packages may be older than 22.13); installed where PATH doesn't look: [lang.js] program in v2.toml, or V2_LANG_JS
  ts: not found; install: https://nodejs.org/en/download (distro packages may be older than 22.13); installed where PATH doesn't look: [lang.js] program in v2.toml, or V2_LANG_JS
config file: none
v2 0.3.2 (VEP/1), linux x86_64
ready: py
not ready: js, ts (see the notes); scripts that don't use them still run
```

A language that is there but can't start (a variable such as `PYTHONHOME` or `NODE_OPTIONS` that breaks
it, a memory limit that is too low) is `broken`, and its note says what to change.

### A project

A folder with a `v2.toml` is a V2 project (see [chapter 14](#14-project-file-v2toml)). Projects
are optional: a single `.v2` file works on its own.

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
| `f"{x:.2f}"`, `x.toFixed(2)`              | `"${x:.2f}"` (`:.Nf` is the only format; pad with `" " * n`) |
| `elif`, `else if`                         | `elif`                                          |
| `a if c else b`, `c ? a : b`              | `c ? a : b`                                     |
| `i += 1`, `i++`                           | `i += 1`                                        |
| `while x < 3:`, `while (x < 3) { }`       | `while x < 3 { ... }`                           |
| `for i in range(3)`                       | `for i in 0..3` (0, 1, 2), or `for i in range(3)` |
| `xs.append(x)`, `xs.push(x)`              | `xs.push(x)`                                    |
| `len(xs)`, `xs.length`                    | `len(xs)`                                       |
| `", ".join(xs)`, `xs.join(", ")`          | `xs.join(", ")`                                 |
| `xs.sort(key=f)`, `xs.sort((a, b) => a.n - b.n)` | `xs.sort(key: x => x.n)`; `xs.sort()` for numbers or strings |
| `enumerate(xs)`, `xs.map((x, i) => ...)`  | `for i, x in xs { ... }`                        |
| `s.strip()`, `s.trim()`                   | `s.trim()`                                      |
| `a // b`, `Math.floor(a / b)`             | `div(a, b)` (`//` starts a comment)             |
| `f(x, key=1)`                             | `f(x, key: 1)` (a V2 word works as the name too: `df.agg(func: "sum")`) |
| `f(**opts)`, `f(...opts)` with a dict     | call it in a block: `@py(f, opts) { f(**opts) }` (`...xs` spreads a list only) |
| `{**a, **b}`, `{...a, ...b}`              | `let c = a.copy()`, then `for k, v in b { c[k] = v }` |
| `for k, v in d.items():`                  | `for k, v in d`, for a dict or a handle with `items()` such as a pandas Series (over a list, two variables are the index and the item) |
| `try: … except E as e:`, `catch (e) { }`  | `try { ... } catch e { ... }` (it catches every error: for one type, test `e.type` and `throw e` for the others) |
| `raise ValueError("bad")`, `throw new Error("bad")` | `throw error("ValueError", "bad")`, or `throw "bad"` |
| `print(x, end="")`, `process.stdout.write(x)` | `print(x, end: "")`                         |
| `print(x, file=sys.stderr)`, `console.error(x)` | `print(x, stderr: true)`                  |
| `open(f).read()`, `fs.readFileSync(f, "utf8")` | `read_file(f)`, and `write_file(f, text)`  |
| `json.loads(s)`, `JSON.parse(s)`          | `from_json(s)`, and `to_json(x, indent: 2)`     |
| `sys.exit(1)`, `process.exit(1)`          | `exit(1)`                                       |
| `sys.argv`, `process.argv`                | `args()` (what follows the file: `v2 x.v2 a b`); in a `@py` or `@js` block they work as usual |
| `input()`, `getpass.getpass()`            | `input()` (`null` at the end of input); `input("Password: ", echo: false)` |

What V2 has no function for comes from the languages. Three that scripts often need:

- random numbers: `import { randint, choice } from py.random`,
- a file's size and when it changed: `import { getsize, getmtime } from py.os.path`,
- the files below a folder `d`:
  `@py(d) { import os; [os.path.join(r, f) for r, _, fs in os.walk(d) for f in fs] }`.

[llms.txt](https://github.com/SirOxygenFish/v2-language/blob/main/llms.txt) has the whole language in a
few hundred lines.

### Coming from the shell

`$1` is `args()[0]`, `$(cmd)` is `exec([...]).stdout.trim()` and `$?` its `.code`.

- `exec` starts one program, not a shell: for a pipe, a glob, `cd dir && make` or `VAR=x cmd`, start a
  shell, `exec(["sh", "-c", "cd build && make"])`, and pass values to it as arguments, not inside the
  command: `exec(["sh", "-c", "cd \"$1\" && make", "sh", dir])`.
- It returns when the program ends, with all its output. To see output as it comes, or to set a time
  limit, run the program from a `@py` block with `subprocess.run` (`timeout=5`).
- What it starts stops when it ends: to leave a job running,
  `exec(["setsid", "-w", "sh", "-c", "job > job.log 2>&1 < /dev/null &"])`. It has no terminal, so it
  can't ask for a password or show a full-screen program such as `vi`.
- `read_file("/dev/stdin")` reads the rest of standard input at once; to read it line by line, call
  `input()` in a loop until it gives `null`.
- In a `@py` block, `shutil.rmtree(path)` removes a folder, `os.replace(a, b)` renames or moves a file,
  and `shutil.copy2(a, b)` copies one.
- To check a folder of scripts: `ok=0; for f in *.v2; do v2 check "$f" || ok=1; done`, then
  `exit $ok` in a CI job, or the job never fails.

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

Source files are UTF-8. Identifiers are letters, digits and `_`, not starting with a digit. Keywords
are listed in the [appendix](#keywords).

A first line that starts with `#!` is skipped, so a script can run as a program:
make `#!/usr/bin/env v2` its first line, mark it once with `chmod +x hello.v2`, then run
`./hello.v2` (its arguments follow, as after `v2 hello.v2`).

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

`str(x)` and `print` show strings inside containers quoted, and whole-number floats keep their `.0`
(from `1e16` on, and below `0.0001`, they print in exponent form: `1e16`, `1e-5`):
`print({k: [1, "a", 2.0]})` shows `{"k": [1, "a", 2.0]}`, while `print("a")` shows `a`. A dict's keys
are strings too: `{k: 1}` is the short way to write `{"k": 1}`. As a key may be any text
(`"favorite number"`), all of them are shown quoted.

**Truthiness.** `null`, `false`, `0`, `0.0`, `""`, `b""`, `[]` and `{}` are *falsy*. Everything
else, including every handle, is *truthy*. A function written as the condition of an `if` or a
`while` is a `SyntaxError`: `if x => 1 {` was meant as `x >= 1`.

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
  belong to, so `func f(x) { let x = 1 }` is an error. So is `let i = i + 1` in a loop's body
  for an `i` declared outside the loop, as it would make a new `i` each turn: write `i += 1`.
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
- A name is usable from its `let` on. Until that line runs, the name means what it means outside the
  body: a variable of an outer scope, or V2's builtin of that name. When there is none, reading it
  is a `NameError` (`'total' is used before its let on line 12`).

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

- `/` always produces a `float`: `7 / 2` is `3.5`; `div(7, 2)` rounds down to `3`. `//` starts a
  comment, so `a // b` is just `a`. V2 reports `n //= 2`, and a `//` with only numbers and signs
  after it, as in `let m = n // 2` or `if n // 2 == 3 {`. It doesn't where a name follows (`n // k`,
  `n // 2 == k`) or a comparison after a number (`7 // 2 == 3`): the rest of the line is a comment.
  `%` follows the sign of the divisor: `-7 % 3` is `2`. Dividing by zero (with `/`, `%` or `div`) is
  a `ValueError`, and so is an `int` result that doesn't fit in 64 bits.
- `+` joins two strings, two lists or two bytes values. `"a" + 1` is a `TypeError` — use
  `"a${1}"` or `"a" + str(1)`.
- `"ab" * 3` is `"ababab"`; `[0] * 3` is `[0, 0, 0]`.
- `==` compares values deeply (`[1, [2]] == [1, [2]]` is `true`). `1 == 1.0` is `true`. Values of
  different types are simply not equal. Two functions or two errors are equal when they are the
  same one.
- `<`, `>` and friends work on numbers and on strings. Comparing anything else is a `TypeError`.
  Strings compare by Unicode code point, so `"Z" < "a" < "Ä"`: to sort without regard to case,
  use `xs.sort(key: s => s.lower())`.
- An object from Python or Lua has its own operators, as in `Decimal("1.10") + 1`
  ([9.2](#92-handles-everything-else)).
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
without a `$` (`"{name}"`). `:.Nf` is the only format: pad with `" " * n`, and for another, such as
`.3e`, format in a block: `@py(x) { f"{x:.3e}" }`.

Strings are indexed by character: `"héllo"[1]` is `"é"`, `"hello"[-1]` is `"o"`,
`"hello"[1:3]` is `"el"`, and `len("héllo")` is `5`. A character is a Unicode code point, as in
Python: an emoji with a skin tone is 2, a family emoji 7, and an `é` written as `e` plus an accent
is 2. Strings are compared as written, not normalized (`import { normalize } from
py.unicodedata`, then `normalize("NFC", s)`, makes one form). JavaScript counts differently:
its `.length` and `indexOf` count UTF-16 units, so an index from JavaScript isn't one in V2.
Case and order don't depend on the locale (`sort` puts `Ç` after `z`): for a language's own, use a
`@js` block, as in `names.sort(new Intl.Collator("tr").compare)` and
`x.toLocaleString("de-DE", {minimumFractionDigits: 2})` (`1.234,50` for `1234.5`).

String methods:

| Method                       | Result                                           |
| ---------------------------- | ------------------------------------------------ |
| `s.upper()`, `s.lower()`     | changed case                                     |
| `s.trim()`                   | without leading/trailing whitespace              |
| `s.split(sep = null)`        | list of parts; without `sep`, split on runs of whitespace with no empty parts: `" a  b ".split()` is `["a", "b"]` |
| `s.lines()`                  | list of lines, split at `\n`, `\r\n` and a lone `\r` (old Mac files); `for line in s.lines()` goes from line to line without making the list |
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
| `map(f)` / `filter(f)`   | new list; `f` gets the item only              |
| `join(sep)`              | string made of the items                      |
| `index_of(x)`            | index or `-1`                                 |
| `get(i, default = null)` | item at index, or `default` if out of range   |
| `copy()`                 | shallow copy                                  |

`push`, `insert`, `sort` and `reverse` change the list and return `null`.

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
and so on. `elif`, `else`, `catch` and `finally` may start a new line. `break` and `continue` work
in `while` and `for`. `a..b` is only allowed in a `for` head; elsewhere use `range(a, b)`, which
returns a list. A `for` loop walks over a snapshot of the list or dict taken when the loop starts,
so changing it inside the loop doesn't affect which items the loop visits. Iterating a handle
iterates the foreign object (see [chapter 9](#9-values-across-the-boundary)).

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
- Deep recursion stops with a `RecursionError` instead of crashing: at most 10,000 calls can be in
  progress at once, or as many as the project's `recursion_limit` says
  ([chapter 14](#14-project-file-v2toml)).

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
- `catch e` catches every error and binds it; `catch { }` without a name is allowed. Rethrow with
  `throw e`. To handle one type, test `e.type` and throw the others again:
  `if e.type == "ValueError" { … } else { throw e }`. A built-in error type can't be the name, so
  `catch ValueError { }` is a `SyntaxError`.
- Every error carries its location and a stack, so you always know **where** it happened.

| Field          | Meaning                                                           |
| -------------- | ----------------------------------------------------------------- |
| `e.type`       | kind, e.g. `"ValueError"`, `"KeyError"`, `"ForeignError"`         |
| `e.message`    | human-readable text                                               |
| `e.file`, `e.line`, `e.col` | where it was raised                                  |
| `e.trace`      | list of stack frames as strings, innermost first                  |
| `e.data`       | optional extra value; for a foreign exception, a dict of its own simple fields (Node's `code`, as `"ENOENT"`; an `OSError`'s `errno` and `filename`; the exit code that `sys.exit(…)` or `process.exit(…)` in a block would have ended with, as `exit_code`), or `null` |
| `e.lang`       | `null` for V2 errors, or the language tag (`"py"`, `"js"`, …)     |
| `e.foreign_type` | the foreign exception class, e.g. `"ZeroDivisionError"`         |
| `e.cause`      | the error this one was raised from (a foreign exception's cause: Python's `raise … from …`, else the exception it was handling, or a group's first one; JS `cause`, else an `AggregateError`'s first error), or `null`; `error()` can't set it |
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

The location is where the error was first thrown; rethrowing with `throw e` keeps it. Control
characters, and those that reorder text on screen, print escaped in the report (`\u{1b}`,
`\u{202e}`), so data in a message can't act on the terminal; `e.message` keeps the text as it is.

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
  `helper.py`), or one that isn't there, is an `ImportError` that says what to do instead.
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
bigger come from the languages you embed.

| Function                                | Does                                                        |
| --------------------------------------- | ----------------------------------------------------------- |
| `print(...values, sep: " ", end: "\n", stderr: false)` | print values separated by `sep`, followed by `end`; `stderr: true` writes to standard error |
| `input(prompt = "", echo: true)`        | read one line from standard input, without the newline; `null` at the end of input. `echo: false` doesn't show what is typed, for a password |
| `len(x)`                                | length of a str, bytes, list, dict or handle                |
| `type(x)`                               | type name as a string                                       |
| `str(x)`, `int(x)`, `float(x)`, `bool(x)` | conversions. From a string, `int` reads digits with a sign, `float` also a point, an exponent, `inf` and `nan`, and spaces around the number are ignored: `int("3.0")` and `int("1_000")` are a `ValueError` |
| `range(end)`, `range(start, end, step = 1)` | list of ints; positional arguments only                 |
| `min(...values)`, `max(...values)`      | smallest / largest of the arguments, or of a list's items when the only argument is a list; all numbers or all strings; on a tie the first wins; no values is a `ValueError` |
| `sum(xs)`                               | sum of a list of numbers: a float if any item is one; `sum([])` is `0` |
| `abs(x)`                                | absolute value of an int or float                           |
| `round(x, digits = 0)`                  | `x` rounded to `digits` decimals, ties to even, as `"${x:.Nf}"` prints it: `round(2.5)` is `2`, `round(2.675, 2)` is `2.67`. `digits` 0 gives an int (a `ValueError` for a float that doesn't fit in one), more gives a float; an int `x` comes back unchanged |
| `div(a, b)`                             | integer division of two ints, rounded down: `div(-7, 2)` is `-4` |
| `from_json(text)`, `to_json(value, indent = null)` | JSON in and out, nested 1,000 levels deep at most. JSON has no NaN or infinity, so `to_json` of one is a `TypeError` |
| `read_file(path, binary: false)`        | file contents as `str`, without a leading byte-order mark, or as `bytes` with `binary: true`. A file that isn't UTF-8, or holds more than 1 GiB, is an `IOError` whose hint shows how to read it |
| `write_file(path, data, append: false)` | write a `str` or `bytes`, replacing the file; `append: true` adds to its end |
| `exists(path)`                          | `true` if a file or folder is there (for a path that ends in `/`, only a folder) |
| `list_dir(path)`                        | list of the names in a folder, sorted as `sort()` sorts strings |
| `make_dir(path)`                        | create a folder and any missing parents; an existing folder is fine |
| `remove_file(path)`                     | delete a file, not a folder (of a link, the link and not what it points to) |
| `script_dir()`                          | absolute path of the folder of the `.v2` file containing the call |
| `exec(argv, input = null)`              | run a program without a shell (below)                       |
| `parallel(items, f, workers: null)`     | `f(item)` for each item of a list, on all the computer's cores at once: the list of results, in the items' order (below) |
| `env(name, default = null)`             | environment variable; one that a `@py` or `@js` block sets (as dotenv does) stays in that language |
| `args()`                                | command-line arguments after the script name                |
| `sleep(seconds)`                        | wait (an int or float ≥ 0)                                  |
| `time()`                                | seconds since 1970-01-01 UTC, as a float                    |
| `exit(code = 0)`                        | stop the program now: other languages run their exit handlers, but `finally` blocks don't run. A shell sees only codes from 0 to 255 |
| `error(type, message, data = null)`     | make an error value                                         |
| `assert(cond, message = "assertion failed")` | throw `error("AssertionError", message)` if `cond` is falsy |
| `to_data(h)`                            | convert a foreign handle to plain V2 data ([9.2](#92-handles-everything-else)) |
| `has_lang(name)`                        | `true` if that language's toolchain was found (`false` for unknown tags); never starts it |

**Paths.** Relative paths in the file functions and in `exec` start at the folder you run `v2` from,
like in Python and Node. For a file next to your script, use `script_dir()`:
`read_file("${script_dir()}/data.csv")`. (`import` and `extern` paths start at the `.v2` file's
folder.) They are taken as written: `~` and `$HOME` are a shell's, so a path that starts with one is
an `IOError`, in `exists` too; write `env("HOME")`. A block that changes its working directory
changes it for its own language only (a compiled block's exported functions and `extern` ones run
inside V2: theirs is V2's).

**Files.** The file functions raise `IOError` when they fail (`exists` returns `false`).
`write_file` replaces a file's contents in place: for a file another program reads, write a new one
and rename it over the old (`os.replace` in a `@py` block). `read_file("/dev/stdin")` reads the rest
of standard input, after what `input()` read, and `write_file("/dev/stdout", data)` writes text or
bytes after what `print` wrote.

**`exec`** runs a program directly, without a shell, so its arguments reach it exactly as given:

```v2
let r = exec(["git", "log", "-1", "--format=%s"])
if r.code == 0 { print(r.stdout.trim()) } else { print(r.stderr, stderr: true) }
```

- `argv` is a list of strings. A program name without a `/` is searched on `PATH`, never in the current
  folder: a program there is run by its path, `exec(["./build.sh"])`.
- A `str` or `bytes` `input` becomes the program's standard input, which is empty otherwise. The
  program runs in V2's working directory and environment (with `PYTHONIOENCODING=utf-8` added when it
  isn't set), with no timeout.
- The result is a dict `{code, stdout, stderr}`, both outputs captured whole (up to 1 GiB each) and
  read as UTF-8 (as UTF-16 after its byte order mark; other bytes become U+FFFD: have the program
  write binary data to a file). A non-zero `code` is not an error; a program killed by a signal has `code` 128 + the signal's
  number. A program that can't start is an `IOError`.
- `exec` returns when the program exits, and what the program started is stopped then, or on Ctrl+C
  ([chapter 2](#coming-from-the-shell) has the way to leave a job running; `exec` waits for one that
  keeps an output open).

**`parallel(items, f)`** calls `f` on the items of a list at the same time, one copy of the program per
core, and gives the list of what it returned, in the items' order:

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
the same order, the same error. What differs:

- Each copy is the program as it was at the call (Linux's `fork`), so `f` sees every variable and
  function, but what it changes in them stays in its copy, where a later item may or may not see it:
  return what you need. Import a module before `parallel` to run it once, not once in each copy.
  Files `f` writes are real files.
- `workers` says how many copies there are (by default one per core, and never more than items). Each
  takes the next item no copy has taken yet, so long items and short ones share out.
- What `f` returns comes back as a copy: it must be data, nested 1,000 levels at most. A function or a
  handle is a `TypeError`. An error from `f` whose `data` or `cause` holds one comes back with both
  `null`.
- An error from `f` (or an `exit()`) ends `parallel` as it ends the loop: the first item, in the items'
  order, whose call fails decides it. Copies busy with later items are stopped and what they printed is
  dropped, but what they did to files stays done. Native code that crashes in a copy is a
  `ForeignError` that a `try` around `parallel` catches ([11.7](#117-limits)); a copy that is killed is
  an `Error` naming its item.
- A copy reads no standard input, and it can't run a block or call into a language that runs in a
  process of its own (Python, JavaScript, TypeScript, Lua), nor a `@go` function: that's an `Error`, so
  do that part before or after `parallel`. `extern` functions work there, and so do those of a `@c`,
  `@cpp`, `@rust` or `@zig` block.
- A copy takes about a millisecond to start, so `parallel` pays off when each item takes that long or
  longer: give it a list of slices, not a million tiny items.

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

Your code is handed to the other language **as written**. V2 doesn't parse it, except for the
signatures of the functions a compiled block exports ([11.2](#112-types)): it looks for the
block's end ([4.2](#42-braces-inside-foreign-code)), removes the common indentation
of the code lines (so you can indent blocks to match the surrounding V2 code; mixing tabs and spaces
there is an error) and blanks out its own `@export`/`@import` lines, keeping line numbers intact.
V2 never pastes V2 values into foreign code. The only code V2 ever adds is the small wrappers it
generates around compiled blocks (chapter 11).

A line is V2's when it starts with the word `@export` or `@import` and a space or a `{` comes next
(`@import down from v2`), or nothing, in a comment or a string of the block too (`// @export f`
starts with something else: that switches one off). All others are the language's own: Python's
decorators (`@cache`, `@app.route("/")`), Zig's `@import("std")`. A line of the language that starts
just like V2's, such as a decorator `@export`, is written with two `@` ([6.1](#61-export)).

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
    @export render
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
    @export bump
}
import bump from counter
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
- The name must be one the block's code can use: a keyword of its language (`class`) is a
  `ValueError` whose message names one that works (`@py(class_: …)`).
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
block's value is `null`. If it is a compound statement (`with`, `for`, `if`, `try`), using the
block's value is an error: put the value on a last line of its own. Definition blocks are statements
only; using one as an expression is a syntax error.

JavaScript reads a `{` at the start as a block of code, so a `js` block whose value is an object is
written `@js { ({a: 1}) }`. In a block of several lines, end a line with `;` when the next one
starts with `(`, `[` or a backtick, or JavaScript reads the two as one.

A block value used as an operand, or followed by `.method()`, must be in parentheses:
`(@py { 1 }) + 2`, `(@py { "ada" }).upper()`.

### 4.6 Output and input

Output from blocks (`print` in Python, `console.log` in JavaScript, `printf` in C, …) goes to the
same place as V2's `print`, **in program order** — even when output is redirected to a file.

One exception: output written *below* the language level (by a Python C extension, `os.write(1, …)`,
`os.system`, or a program a block starts) goes to standard error instead, as V2 talks to the worker
over its output, and can come before the block's own prints.

Blocks see where V2's output goes (`sys.stdout.isatty()`, `process.stdout.isTTY`) and the terminal's
size when the language started, so colors and live progress bars (rich, tqdm, chalk, ora) show on a
terminal and stay out of a file with `v2 x.v2 > out.txt`.

Blocks read standard input too: V2's `input()` and all blocks share it, and each takes what comes
next, from the terminal, a pipe or a file:

```v2
let title = input()                          // the first line
let columns = @py { input().split(",") }     // the second
let rows = @js { require("fs").readFileSync(0, "utf8").trim().split("\n") }  // the rest
print(title, columns, len(rows))
```

Each language does it in its own ways: `sys.stdin`, `input()` and `getpass` in Python,
`process.stdin`, `readline` and `fs.readFileSync(0)` in JavaScript, `io.read` and `io.lines` in Lua.
No block can go back in the input: `sys.stdin.seek(0)` is an error, for a file too.

Python's debugger asks there too: put `breakpoint()` in a `@py` block. At `input()` the arrow keys
don't edit the line, even after `import readline`. Reading waits for input, also when a block has made
it non-blocking: `select` tells whether there is any. `getpass` needs the terminal as standard input:
with data piped in it is an error, as it would take a line of that for the password. (Without any
terminal, as in CI, it takes the next line, as in plain Python.)

A `@js` block that goes on reading after its last line, as with `rl.question("Name? ", f)` or
`process.stdin.on("data", f)`, is done when it has read what it wants: at `rl.close()`, or at the end
of the input. What such a listener throws is the block's error, for V2's `catch`.

A compiled block that runs as a program ([11.4](#114-compiled-action-blocks-run-a-program)) and a
`run` language ([13.1](#131-run-execute-a-file)) get what comes next as their standard input. So does
a program that a block starts (`subprocess`, `child_process`), but it misses what the block has read
ahead, and from a pipe what V2 has: read that in the block and pass it on. So does code that opens the
input itself, as `open(0)`, `os.read(0, n)`, `createReadStream("/dev/stdin")` and `fs.promises` do; by
its path a file starts at its first line again. What a program reads ahead itself, as C's `fgets` does
from a pipe, is gone for what comes after it, and so is what a language has read when it crashes or
`call_timeout` stops it. The prompts of git, ssh and sudo fail at once in a block, as they ask the
terminal itself, which a block's programs don't have.

A program that needs no input can still take it: ffmpeg or ssh, started for each line of an `input()`
loop, gets the lines after it. Give such a program none: `stdin=subprocess.DEVNULL` in Python,
`stdio: ["ignore", "inherit", "inherit"]` in JavaScript, `< /dev/null` in a shell.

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
language and stays until your program ends, so everything in it survives. `sys.argv`, `process.argv`
and Lua's `arg` hold your script's path and arguments, as in a script of that language. Compiled
languages build a native library (a program, for a block without `@export`:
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
    @export spread
}
import spread from stats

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
  ([14](#14-project-file-v2toml)). For conda, see [chapter 7](#7-importing-foreign-packages).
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
- Blocks run in Python's UTF-8 mode, so `open()` reads and writes UTF-8 unless given an encoding
  ([Troubleshooting](#troubleshooting) has those of files from Windows).
- The value of a block is its last expression, like in a Jupyter cell
  ([4.5](#45-getting-values-out-blocks-as-expressions)).
- On Python 3.10 an error's column (`e.col`, the caret) is where its line's Python code starts: 3.10
  doesn't report columns.
- `sys.exit()` inside Python raises a `ForeignError` instead of ending your program; V2's own
  `exit(3)` ends it. In blocks, `__name__` is not `"__main__"`, so a block with
  `if __name__ == "__main__":` is an error at that line: call `main()` directly.
- `multiprocessing` workers that are started rather than forked (the default from Python 3.14) can't
  load functions and classes defined in `@py` blocks, and a `Pool` using them never finishes. Put
  them in a `.py` file next to the `.v2` file and import them from there. An object whose class a
  block defined may fail to unpickle in another run.

### JavaScript — `@js`

- Found as `node`. Override with `[lang.js] program`.
- Blocks run as scripts with `require` available; `import` *statements* are not allowed inside
  blocks — use `require(...)`, `await import(...)` in an exported async function, or
  `@import x from js.package` ([chapter 7](#7-importing-foreign-packages)).
- `require` finds packages the way Node does ([chapter 7](#7-importing-foreign-packages)).
- If a function returns a Promise, V2 waits for it.
- JavaScript has no keyword arguments: calling a JS function with named arguments is an
  `ArityError`.
- A JS function is called with `new` when it is a `class`, or an old-style constructor whose
  `prototype` has its own properties besides `constructor` (like Node's `EventEmitter`); other
  functions are called plainly.
- `process.exit()` inside a block throws an error instead of stopping its worker. After Ctrl+C at a
  prompt of the block's it stops V2, as Ctrl+C does elsewhere.
- Each block runs in its own JavaScript realm. `x instanceof Array`, `e instanceof Error` and the like
  hold for what Node, packages and V2 make too, but `x.constructor === Object` doesn't.

### TypeScript — `@ts`

- Runs on the same Node worker as `@js`, with the types stripped first by Node's built-in type
  stripping. Settings go in `[lang.js]`; `ts` has none of its own.
- Types are **not checked** — run `tsc` yourself if you want checking.
- Stripping only removes type syntax. `enum`, a `namespace` with values, constructor parameter
  properties (`constructor(private x: T)`), `import x = require(…)`, `export =` and `<T>x` casts are
  code, and raise a `ForeignError` whose hint says what to write instead (a const object for an
  `enum`, `x as T` for a cast), in a block and in a `.ts` file alike. Decorators don't run either.
- Node doesn't read `tsconfig.json`: to it a `"paths"` alias (`@/lib`, `~/utils`) is a package
  that isn't installed. Import by a relative path, or name the alias in `package.json` `"imports"`
  (`"#lib/*": "./lib/*"`).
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
  action block starts afresh each time it runs. `@export` names globals of the block, or fields of the
  table it returns (`return M`), not `local`s.
- `nil` is `null`; inside lists and dicts it is `V2.null`, as a Lua table can't hold `nil`: compare with
  it (`d.x == V2.null`), as it counts as true. Its `type()` is `"userdata"`, so `next()` doesn't take it.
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
- Lua functions take no named arguments: calling one with them is an `ArityError`. A call, or a block's
  `return`, gives the first result only: for more, such as `nil` and an error's text, return a table.
- A coroutine can't yield while a V2 function it called is still running: that `coroutine.yield`
  raises an error (`attempt to yield across a call into V2`), as Lua's own yields across a C
  call do. Yield before the call or after it returns.
- `import f from lua.mod` is `require("mod")`, which looks in the `.v2` file's folder and the
  project root first, so a `mod.lua` next to the script is found. `import lua.mod as m` gives the
  whole module as a handle.
- `os.exit()` raises a `ForeignError` (`e.data.exit_code`) instead of ending your program; V2's
  own `exit(3)` ends it.
- `error("text")` is a `ForeignError` whose `foreign_type` is `"error"`; `error({type =
  "ParseError", message = "bad input"})` names the type, and the table's other plain fields are
  `e.data`.

### C — `@c`, C++ — `@cpp`, Rust — `@rust`, Zig — `@zig`, Go — `@go`

- Found as `cc`/`gcc`/`clang` (C) and `c++`/`g++`/`clang++` (C++). Rust is `rustc`, Zig is `zig`, Go
  is `go` (with cgo); Rust and Go need a C compiler too. Override with `[lang.c] program`, add flags
  with `[lang.c] flags`.
- A block links a library, zlib say, with `flags = ["-lz"]` in `[lang.c]` (the same in `[lang.cpp]` and
  `[lang.zig]`), Rust with `#[link(name = "z")]` above the `extern` block, and Go with
  `#cgo LDFLAGS: -lz` in the comment above `import "C"`.
- Standards: C11, C++17, Rust edition 2021 (`flags = ["--edition=2024"]` in `[lang.rust]` takes
  another, from 2018 on), and for Go what the `go` you have builds by default. Zig changes its
  language and standard library between versions: write a Zig block for the `zig` you have.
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
@export name
@export { name1, name2 }
@export *
```

- One name needs no braces, several do. The list in braces may span several lines.
- `@export *` (or `@export { * }`) exports every function (and, in Python, class) the block **defines**.
  In `py`, `js`, `ts` and `lua` blocks it skips names starting with `_`; in Python it also leaves out
  names the block imported. In `js` and `ts` blocks it exports the top-level `function` declarations and
  every top-level `var` holding a function, including one set from `require(...)` (names from the
  block's `@import` lines are not included); list `const`, `let` and `class` names explicitly. In
  `lua` blocks it exports the block's global functions, not its args or imported names; list a
  table (an object, a module) explicitly. In
  compiled blocks it exports every non-`static`, non-`inline` function except `main` whose
  signature V2 can convert; the others are left out, and an import of one says why.
- In `py`, `js`, `ts` and `lua` blocks you may also export a constant, e.g. `@export VERSION`; V2
  copies its value when the block loads (a Lua table holding functions, like `Point` in
  [Lua](#lua--lua), comes as a handle). Compiled blocks export functions only.
- Exporting a class (Python) or constructor (JS) gives you a function that returns handles, and its
  own members work too, from a block or a package: `Temp.unit`, `Temp.parse("3")`, `Temp.unit = "F"`,
  `Path.cwd()` after `import Path from py.pathlib`. So do a function's own properties
  (`dayjs.extend` after `import default as dayjs from js.dayjs`). They belong to the object
  the name had when its first member was used: a block that binds the name to something else later
  changes what a call reaches, not what its members are.
- A listed name that isn't a variable of the block is taken from the table a `lua` block returns
  (`return M`, as a module's file ends), or from `module.exports` in a `js` or `ts` block.
- Every exported name is checked when the block loads; a missing name is an `ImportError`.
- A name that isn't a valid V2 name (JavaScript's `$x`) goes in quotes: `@export "$x"`. Compiled
  blocks export functions by plain name; a quoted name there is a `SyntaxError`.
- If your foreign code has a line that V2 would take for its own ([4.1](#41-syntax)), such as a
  decorator `@export` without arguments or a CSS `@import "a.css"` in a template literal, write
  `@@export` / `@@import` and V2 passes it through with a single `@`. `@export("api")` and Zig's
  `@import("std")` stay as they are.

### 6.2 `import`

```text
import name [as alias] from SELECTOR                // V2 code
import { name [as alias], ... } from SELECTOR       // V2 code, several names
import MODULE_SELECTOR as alias                     // V2 code, a whole module
@import name [as alias] from SELECTOR               // inside a block, on its own line
@import { name [as alias], ... } from SELECTOR      // the same, several names
```

V2 code has one `import`: with a path it loads another V2 file ([3.10](#310-modules)), with
names or a package selector it imports from blocks and packages. `@import` is only for blocks.

Names are written as they are. Only one that V2 can't write (JavaScript's `$x`) goes in quotes. In V2
code that one needs a V2 name after `as`, and so does a V2 keyword:
`import { "$x" as dx, from as rx_from } from js.pkg`.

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

Inside a block, `@import` brings in functions only: a constant that a block or package exports, or a
V2 variable that holds data, is an `ImportError` (`'VERSION' is a constant — pass it in as a block
arg`): at the `@import` when V2 can already tell, else when the block calls the name. Until then it is
a function, so `if DEBUG` is true.

### 6.3 Ambiguity rules

If a name is exported by two blocks and you import it from `@py` (all Python blocks), V2 cannot
guess which one you mean:

```text
ImportError: Import of 'mean' from '@py' is ambiguous (exported by blocks 'stats' and 'calc')
             — use @py.stats or @py.calc
```

- It doesn't matter which blocks have run: a block counts as soon as its `@export` list names the
  name, and a block with `@export *` counts once it has run.
- Naming a specific block (`stats` or `@py.stats`) always resolves the ambiguity.
- A block exported with `@export *` can still be imported selectively.

### Errors

| Situation                              | Message                                                     |
| -------------------------------------- | ----------------------------------------------------------- |
| name not exported                      | `'sprad' is not exported by 'stats' — did you mean 'spread'? (or should its @export say 'sprad'?)` |
| no block has that label                | `no block in this file is labeled 'stat' — did you mean 'stats'?` |
| the selector starts with a V2 module's name (`import "./lib.v2" as lib`) | the hint says to use `lib.total` directly, or in a block, to give it a name first (`let total = lib.total`) and `@import total from v2` |
| the block has no `@export`             | `block 'stats' exports nothing: add @export mean inside it` |
| the same, and it is a `@c`, `@cpp`, `@zig` or `@go` block | at the block, which would be a program: `block 'stats' defines functions but no main: add @export mean to call them from V2, or write main to run the block as a program` |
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
import chunk from js.lodash

print(mean([1, 2, 3, 4]))           // 2.5
print(chunk([1, 2, 3, 4, 5], 2))    // [[1, 2], [3, 4], [5]]
```

- `py.name` imports a Python module; dotted names work: `import join from py.os.path`. The name you
  `pip install` isn't always the one you import: PyYAML is `py.yaml`, opencv-python `py.cv2`,
  beautifulsoup4 `py.bs4`, Pillow `py.PIL`.
- `js.name` imports an npm package, or a Node built-in (`js.fs`, `js.path`). Names with other
  characters are quoted: `import format from js."date-fns"`, `import z from js."@scope/pkg"`.
- A JavaScript default export has the name `default`: `import default as dayjs from js.dayjs`. (Without
  `default as`, V2 looks for an export named `dayjs`.)
- `lua.name` is Lua's `require("name")`, dots included (`lua.socket.http`).
- **Whole module as a handle:** `import py.numpy as np` (or `lua.string as s`) gives you the module
  itself. If a JavaScript package *is* a function (`module.exports = function …`), the handle can be
  called directly. A function imported by name is a V2 `func`, and its own properties work too
  (`dayjs.extend`, [6.1](#61-export)). For an ES module, what its default export holds is under
  `.default`: `chalk.default.red("x")`.

```v2
import py.numpy as np
let a = np.array([1, 2, 3])
print(a.mean())                        // 2.0
print(to_data(a * 2))                  // [2, 4, 6] — numpy's own * (9.2)
```

**Files of your own.** A `helpers.py` next to the `.v2` file, or in the project root, is `py.helpers`,
and a `stages/clean.py` there `py.stages.clean`. A `mod.lua` is `lua.mod`. A JavaScript file is a quoted
relative path from the `.v2` file's folder: `import render from js."./helpers.js"`, a TypeScript one
`ts."./helpers.ts"`. Node runs a TypeScript file as it is written: its imports of other `.ts` files name
them with `.ts`, a type is imported with `import type`, and a `.jsx` or `.tsx` file has to be compiled
first. A `.js` file that uses `import` or `export` in a folder whose `package.json` says
`"type": "commonjs"` (as `npm init` writes) needs the extension `.mjs`.

### Where packages come from

V2 does not install packages for you. Install them with the language's own tools, in your project
folder:

- **npm:** `npm install lodash` makes `node_modules`, where Node finds it.
- **Python:** the system's Python refuses `pip install` outside a virtual environment
  ("externally-managed-environment"). Make one, and name it in `v2.toml`:

  ```bash
  python3 -m venv .venv            # on Ubuntu and Debian, first: sudo apt install python3-venv
  .venv/bin/pip install pandas
  ```

  ```toml
  [python]
  venv = ".venv"
  ```

  (Activating it before running `v2` works too, and so do the distribution's own packages, such as
  `sudo apt install python3-requests`, with the system's Python.)
- **uv:** `uv add pandas` in your project (or `uv venv`, then `uv pip install pandas`) makes the same
  `.venv` for that `v2.toml`; or run `uv run v2 main.v2` without one.
- **conda:** run `v2` where the environment is activated (`conda activate sales`; some packages need
  that), or name its Python: `[lang.py]`, then
  `program = "/home/you/miniconda3/envs/sales/bin/python"`. `conda run` as the program needs
  `--no-capture-output` after `run`, as V2 talks to Python over its input and output.

Where each language looks:

- **Python:** the `.v2` file's folder, the project root, then its normal module path (your `PYTHONPATH`;
  the standard library; installed packages, the venv's when one is set). For another folder, add it to
  `sys.path` in a `@py` block first.
- **Node:** the `node_modules` folders from the `.v2` file's folder upwards, then your own
  `NODE_PATH`. `js.pkg` loads a package the way `require()` does; for the rare one that offers only
  an `import` entry, or a name that only its `import` build has, the error's hint shows how to load
  it in a `@js` block.
- **Lua:** `name.lua` or `name/init.lua` in the `.v2` file's folder or the project root, then Lua's own
  `package.path` and `package.cpath` (your `LUA_PATH`, a LuaRocks tree).

The project root, the venv and the `v2.toml` are the script's you run: a `.v2` file imported from
another project uses them too.

**One of each name per run.** One worker serves every `.v2` file in a run, so a module or package is
loaded once: a local `json.py`, or two `util.py` in different folders, collide, and importing the
second is an `ImportError` that names both files (in Lua it gets the first, without an error). Give
yours another name. A later `.v2` file whose folder has another copy of a JavaScript package gets
the first one, and V2 says so on standard error; `require()` in a `@js` block gets the folder's own.

A module that doesn't exist is an `ImportError` with the language's own message
(`No module named 'pandas'`) and a hint, raised at the `import`, or when the language starts or at
the first call if the `import` [waited](#when-a-language-starts). What a package prints as it loads
comes then too. A `@py` or `@js` block's own `import` or `require()` of a package that isn't there
gets the same hint, on a `ForeignError`.

---

## 8. Cross-language calls and callbacks

Blocks import too, with `@import` **inside** them, so every language can call every other — and V2
itself.

```v2
@py calc {
    def square(x):
        return x * x
    @export square
}

@js report {
    @import square from calc
    @import mean from py.statistics
    function summary(xs) {
        return `squares: ${xs.map(x => square(x))}, mean: ${mean(xs)}`;
    }
    @export summary
}

import summary from report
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
    @import log_line from v2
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
    @export sort_by
}
import sort_by from sorter

let people = [{name: "Ada", age: 36}, {name: "Grace", age: 85}, {name: "Linus", age: 21}]
let by_age = sort_by(people, p => p.age)
print(by_age.map(p => p.name))            // ["Linus", "Ada", "Grace"]
```

Python calls the V2 function once per item; each call crosses back into V2 and returns.

JavaScript calls a callback with everything it has (`xs.map(f)` passes the item, its index and the
array), and a V2 function called from JavaScript ignores what it doesn't take, as a JavaScript one does,
so `xs.map(f)` works with `func f(x)`. From Python, extra arguments are an `ArityError`. So are, from
both, fewer arguments than the function declares: give such parameters a default, `(x, y = null) => …`.

A V2 function that foreign code keeps (a listener, a callback stored on an object) keeps the
variables it uses alive until the foreign side lets go: Python at once, JavaScript when its garbage
collector next runs. If one of those variables holds the foreign object that keeps the callback,
neither side can let go: give the callback what it needs as an argument, or set that variable to
`null` once it is done.

### 8.3 Compiled code calling other languages

Compiled blocks can import too. Because C, C++, Rust, Zig and Go have no common dynamic data type,
imported functions there take and return **JSON text** (see
[11.6](#116-calling-other-languages-from-compiled-code)):

```v2
@rust stats {
    @import mean from py.statistics
    fn average(a: f64, b: f64) -> f64 {
        let json = mean(&format!("[[{}, {}]]", a, b)).expect("python failed");
        json.parse().unwrap()
    }
    @export average
}
import average from stats
print(average(3.0, 4.0))   // 3.5 — Rust called a Python library
```

### 8.4 Rules

- Calls may nest (V2 → Python → V2 → JavaScript …) up to 64 levels deep. A call from one block's
  language straight into another's (an `@import` inside a block) goes through V2, so it counts as
  two.
- Each call between processes takes about 10 microseconds, and each run of a `@js` action block
  about 0.3 ms: keep tight loops inside one language (["Is it fast?"](#faq) says how).
- A call into another language waits for its answer and gives the value: a JavaScript Promise or a
  Python coroutine is awaited. So `Promise.all` over such calls makes them one after another, and in
  Python `await` or `asyncio.gather` on one is a `TypeError`: keep the concurrent part in one
  language. While JavaScript is itself waiting on a call it made (JS → … → this JS function), its
  event loop can't run, so a function called then can't return a Promise (an error); in Python that
  is so only for a call made inside an `async` function.
- V2's `for` can't walk an async generator: collect it in its language
  (`@js(h) { Array.fromAsync(h) }`) and loop over the list.
- Foreign code can call into V2 (an imported function or a V2 callback) only while V2 is waiting
  on that language — during a call or block V2 started. A call from a timer, background thread or
  event handler that fires while its worker is idle fails with an error inside the foreign
  language. A callback can be stored and used again during a later call.
- JavaScript timers, sockets and other async work run only while V2 is waiting on a JS Promise (and
  for a moment right after each call returns): to let them finish, export an async function and call
  it. When the program ends, what is still waiting gets about a second more (as Python's threads
  do), and an error in it ends the run with exit code 1; a language still running then is stopped,
  with a note on standard error.
- A foreign function may only call V2, or read standard input, on the thread V2 called it on. In
  Python that rules out a thread pool that maps a V2 function, and callbacks Python runs in helper threads
  (`Pool.apply_async(callback=…)`, `Future.add_done_callback`): do the threaded work in Python, loop
  over `imap_unordered` or `as_completed` there, and call V2 with the results.
- A time limit made with Python's `signal` module (`signal.alarm`) can't cut V2 short: what its
  handler raises while the block waits for V2 comes out of that call when V2 has answered.
- When an imported function (another language's, or V2's) throws, the foreign code that called it
  gets a `V2Error` exception with `type`, `message`, `data`, `lang` and `foreign_type`. The name is
  there in Python and JavaScript without importing anything: `except V2Error as e:`,
  `e instanceof V2Error`. Raised by a block itself, `V2Error("text")` is an error of type `Error`,
  as V2's `throw "text"` is.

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
| `bytes` | `bytes`             | `Buffer`                           | `V2.bytes(s)`             | `const void*`, `const unsigned char*` (C++: 11.2) | `&[u8]`, `Vec<u8>` |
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
sent (as JSON text), and V2 data sent out can't be nested more than 256 deep (`ConvertError`); deeper
parts of data coming back stay handles.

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
| operators (Python, Lua) | `h + 1`, `2 * h`, `-h`, `h < x`, `h == x`, `x in h`, `h += 1` |
| iterate                | `for x in h { }`, `for i, x in h { }` |
| print / `str(h)`       | the foreign text form      |
| convert to data        | `to_data(h)`               |

A list or dict read through a handle is a copy: `c.plugins.push(x)` changes the copy, not the
object's list. Set it whole, `c.plugins = c.plugins + [x]`, or call a method of the object.

**Operators on a Python or Lua object** are its own. `+`, `-`, `*`, `/`, `%`, `**`, `<`, `<=`, `>`,
`>=`, `==`, `!=` and Python's `in` do what they do in its language, on whichever side it is:

```v2
import { Decimal } from py.decimal
import { date, timedelta } from py.datetime

let price = Decimal("19.90")
print(price * 3 + 1)                          // 60.70
print(price > 10, price == Decimal("19.9"))   // true true
print(date(2026, 3, 1) - timedelta(days: 1))  // 2026-02-28
```

- Each one calls the object's language ([8.4](#84-rules)), so a long calculation belongs in a block.
  The other side crosses as an argument does (9.1); with an object on each side, the left one's
  language is called.
- A comparison gives `true` or `false`. A numpy array or a pandas table compares item by item, so
  `a > 1` is its `ValueError`: do that in a block, `@py(df) { df[df["revenue"] > 100] }`, or with a
  method, `df.query("revenue > 100")`.
- `a += b` is `a = a + b`: `a` gets a new object, and the old one stays as it was.
- To put a Python object into text, write `"${h}"`: `"%s" % h` is a `TypeError`.
- An object is always equal to itself, and never to `null`, a function or another language's object.
  In a list or dict (`x in xs`, `xs == ys`, `xs.index_of(x)`) it is equal only to itself.

Iterating a Python mapping, a JS `Map` or a Lua table that isn't a list works like a dict:
`for k in h` gives keys, `for k, v in h` keys and values. With two variables, so does a Python
object with an `items()` method (a pandas Series or DataFrame); with one it gives what Python's own
`for` gives (a Series: its values). Other handles give items, or index and item with two variables:
V2 never unpacks pairs, so write `for k, v in h`, not `for k, v in h.items()`.

`to_data(h)` asks the handle's language to turn the object into plain data. Call it on the handle
itself: a list or dict that has already arrived keeps the handles in it (`xs.map(to_data)` converts
a list of handles). Containers are converted recursively; Python sets and JS `Set`s become lists, JS
typed arrays (`Float64Array`, …) lists of their numbers, JS `Map`s dicts, and mapping keys that are
numbers, booleans or `None`/`null` become strings (`1` → `"1"`, so a pandas Series with the default
index gives `{"0": …, "1": …}`). Other objects use their `to_dict()` method if they have one,
otherwise `tolist()`. A Lua table converts by 9.1's rule, its metatable ignored, so an object gives
its fields. Anything else (a `datetime`, a class instance without those methods, an int beyond 64
bits) is a `ConvertError` whose message shows a block that makes plain data of it, as in
`@py(h) { h.isoformat() }`. For a table over the 64 MiB limit (9.1), convert part of it
(`to_data(df.head(1000))`), or keep it in Python and write it to a file.

**Handle rules:**

- JavaScript has no operators for its objects: `d + 1`, `d < d2` and `x in d` are a `TypeError`, as
  is slicing (`h[1:3]`) on any handle, and `d == d2` checks whether they are the same object. Do the
  work inside a block — `@js(d) { d.getTime() + 1000 }` — call a method, or convert with
  `to_data(h)`.
- A handle belongs to its language. Passing a Python handle to a JavaScript function is a
  `ConvertError`: convert it with `to_data(h)` first, or in a block (`@py(h) { h.isoformat() }`). A
  callable handle (a function, method, class or callable object) is the exception: the other
  language gets a function that calls it.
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
    @export ratio
}
import ratio from risky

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
    @export hypot3
}

@cpp words {
    #include <string>
    #include <algorithm>
    std::string reversed(std::string s) {
        std::reverse(s.begin(), s.end());
        return s;
    }
    @export reversed
}

@rust primes {
    fn count_primes(limit: u32) -> u32 {
        (2..limit).filter(|n| (2..*n).take_while(|d| d * d <= *n).all(|d| n % d != 0)).count() as u32
    }
    @export count_primes
}

@zig stats {
    fn mean(xs: []const f64) f64 {
        var sum: f64 = 0;
        for (xs) |x| sum += x;
        return sum / @as(f64, @floatFromInt(xs.len));
    }
    @export mean
}

@go loud {
    import "strings"
    func shout(s string) string {
        return strings.ToUpper(s) + "!"
    }
    @export shout
}

import hypot3 from fastmath
import reversed from words
import count_primes from primes
import mean from stats
import shout from loud

print(hypot3(1, 2, 2))          // 3.0
print(reversed("stressed"))     // desserts
print(count_primes(100000))     // 9592
print(mean([1.0, 2.0, 4.5]))    // 2.5
print(shout("hi"))              // HI!
```

You don't write `extern "C"`, `#[no_mangle]`, Zig's `export` or any other export boilerplate: V2
generates a small C-compatible wrapper for each exported function. The wrapper also catches C++
exceptions, Zig errors, and the errors and panics of Rust and Go, and turns them into a
`ForeignError` instead of crashing your program.

**Files next to the script.** The `.v2` file's folder is an include directory for C and C++, so
`#include "helpers.h"` finds a header there, and native libraries that a C, C++, Rust or Zig block with
`@export` links against are found there when it loads (a Go block names their folder itself, in its
`#cgo LDFLAGS`: `-Wl,-rpath,/the/folder`). In `flags`, a path starting with `./` or `../` (on its own or
right after `-I` or `-L`) is relative to the folder of the `v2.toml`.

### 11.2 Types

V2 reads each exported function's signature from the source. Supported types:

| Kind      | C / C++                                                   | Rust                      | Zig                       | Go                        | V2 value |
| --------- | --------------------------------------------------------- | ------------------------- | ------------------------- | ------------------------- | -------- |
| integers  | `char`, `short`, `int`, `long`, `long long`, `unsigned …`, `int8_t`…`uint64_t`, `size_t` | `i8`…`i64`, `u8`…`u64`, `isize`, `usize` | `i8`…`i64`, `u8`…`u64`, `isize`, `usize`, `c_int`, `c_long`, … | `int`, `int8`…`int64`, `uint`…`uint64`, `uintptr`, `byte`, `rune` | `int`; a C `char` also takes a `str` of one ASCII character (`","`) |
| floats    | `float`, `double`                                         | `f32`, `f64`              | `f32`, `f64`              | `float32`, `float64`      | `float` (an `int` argument is converted) |
| bool      | `bool`                                                    | `bool`                    | `bool`                    | `bool`                    | `bool`   |
| text in   | `const char*`, `std::string`, `std::string_view`          | `&str`, `String`, `&String` | `[]const u8`              | `string`                  | `str`    |
| text out  | `const char*`, `char*`, `std::string`                     | `String`, `&str`          | `[]const u8`              | `string`                  | `str`    |
| bytes in  | `const void*`, `const unsigned char*`, `const std::vector<unsigned char>&` (or `char`) | `&[u8]`, `Vec<u8>`, `&Vec<u8>` | — | `[]byte` (a copy)         | `bytes`  |
| bytes out | `std::vector<unsigned char>` (or `char`)                  | `Vec<u8>`                 | —                         | `[]byte`                  | `bytes`  |
| nothing   | `void`                                                    | `()` / no return type     | `void`                    | no result                 | `null`   |
| lists     | a pointer to a number, `bool`, pointer or struct (`double* xs`, `const int* xs`); `std::vector<T>` | `&[T]`, `&mut [T]`, `Vec<T>`, `&Vec<T>` | `[]const T`, `[]T`  | `[]T`                     | `list` |
| dicts     | a struct, by value, by pointer or by C++ reference        | a `#[repr(C)]` struct `S`, `&S`, `&mut S` | an `extern struct` `S`, `*const S`, `*S` | a struct type `S`, `*S` | `dict` |
| callbacks | a function pointer (`int (*f)(int)`), `std::function<int(int)>` | `extern "C" fn(i64) -> i64` | `*const fn (i64) callconv(.c) i64` | `func(int64) int64`   | function |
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

```v2
@cpp paths {
    #include <algorithm>
    #include <string>
    #include <vector>
    using namespace std;
    struct Point { double x = 0, y = 0; };
    vector<string> longest_first(vector<string> words) {
        stable_sort(words.begin(), words.end(), [](auto& a, auto& b) { return a.size() > b.size(); });
        return words;
    }
    void move(vector<Point>& points, const Point& by) {
        for (auto& p : points) { p.x += by.x; p.y += by.y; }
    }
    @export { longest_first, move }
}
import { longest_first, move } from paths
print(longest_first(["a", "ccc", "bb"]))    // ["ccc", "bb", "a"]
let points = [{x: 1.0, y: 1.0}, {x: 2.0, y: 0.0}]
move(points, {x: 10.0, y: 0.0})
print(points)                               // [{"x": 11.0, "y": 1.0}, {"x": 12.0, "y": 0.0}]
```

- A list or a dict is copied in for the call, and the function's changes are copied back after
  it, unless the pointer is `const` (in C++: `std::vector<T>&` and `S&` copy back, `const` ones and
  a vector by value don't; in Rust: `&mut` copies back, `&` and `Vec<T>` don't; in Zig:
  `[]T` and `*S` copy back, `[]const T` and `*const S` don't; in Go: `[]T` and `*S` copy back,
  `S` doesn't).
- C and C++ read the structs, typedefs and enums the block defines above the function, as
  `extern` reads them ([12.1](#121-structs)), and the compiler checks each one. A type that it has
  otherwise than the text says (packed or redefined by a macro, or changed by an `#if`, which V2
  doesn't follow) is a native pointer where the function takes or gives a pointer to it; a function
  that needs its value can't be exported, nor one with a pointer to a type of C's own that a macro
  redefines (`#define float double`) or, in C, to an enum with a macro before its name (`enum PACKED
  level`). Rust takes structs marked `#[repr(C)]` (not `packed` or
  `align`), whose fields are numbers, `bool`, arrays `[T; N]` or such structs; the items of a Rust
  list are numbers, `bool`, such structs or text (`&[&str]`, `&[String]`, `Vec<String>`, but not
  `&mut [String]`). Zig takes `extern struct`s whose fields are numbers, `bool`, arrays `[N]T` or
  such structs; Go, the block's struct types whose fields are numbers, `bool`, arrays `[N]T` or such
  structs (no embedded fields).
- A C++ `T&` takes what a `T*` takes, but `null`; `const T&` of a number takes the number. The items
  of a `std::vector` are numbers, `bool`, pointers, structs or `std::string`s; one taken as
  `std::vector<T>&` must keep its length, and one of strings is taken as `const` or by value. A C++
  struct or class may have constructors, member functions and default values, but its fields are all
  public and none is a `std::string` or another type that can't be copied as bytes. V2 passes every
  argument itself: it doesn't see default values.
- Results: a struct comes back as a dict, a `std::vector<T>`, a Rust `Vec<T>` or a Zig or Go slice
  as a list (of bytes, as `bytes`), a C pointer to a type V2 knows as a typed pointer
  ([12.2](#122-pointers-out-parameters-and-arrays)), a callback V2 made as its V2 function, any
  other as a native pointer.
- What a C++ function throws comes back as a `ForeignError` whose `foreign_type` is the exception's
  type (`std::out_of_range`) and whose message is its `what()`. A text that is thrown itself (`throw
  "no such file"`, or a `std::string`) is the message, its `foreign_type` `const char*` or
  `std::string`; of anything else V2 only says `unknown C++ exception` (`"unknown"`).
- A Rust function may return a `Result<T, E>`, or an alias of it that is written `Result<T>` too
  (`io::Result<T>`): an `Err` comes back as a `ForeignError` whose `foreign_type` is the error's type
  (`String`, `io::Error`, `Box<dyn Error>`) and whose message is its text (its `Display`, else its
  `Debug`).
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

For anything else (a map, or in Zig and Go a list of strings), pass JSON text as a string and
parse it on the other side, or export a function with a simpler signature. For a method, a generic
function, a function in a module, or a signature that V2 can't read (heavy macros, templates,
overloads), export a small wrapper function with a plain signature that calls it.

**Who frees returned strings:** a returned `const char*` must point to memory that stays valid (a
literal or a static buffer); V2 copies it. A returned `char*` must be a literal, a static buffer, or
from `malloc`; V2 copies it, and frees one from `malloc`: return a text that a library keeps for
itself (`strerror`'s) as `const char*`. A Rust `String` or `&str`, a C++ `std::string` and Go's
strings and slices are handled for you. A Zig slice (text or a list) is copied and never freed:
return a literal, static data or memory you keep.

**`null` and named arguments:** a `const char*` parameter accepts `null` (passed as `NULL`), and so
does a C pointer; `std::string`, `std::vector`, `&str`, `String`, Rust slices, `Vec` and references
don't, nor do Zig's and Go's (`ConvertError`). Native functions take positional arguments only —
named arguments are an `ArityError`.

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

If there is no `main` function, V2 wraps the block in one: `#include`, `use` and Go's `import` lines
stay at the top, and C/C++ wrappers also include `<stdio.h>`, `<stdlib.h>` and `<string.h>`. A
wrapped block holds statements only: to define helper functions, write `main` yourself (Rust allows
functions inside `fn main`, so a wrapped Rust block may define them). Zig programs and libraries
link the C library, so `extern "c"` functions such as `printf` work. A Zig program's panic prints
`panic: <message>`, without a stack trace, and ends it (`ExitError`), unless the program declares
its own `panic`.

The program's error output is shown live. A non-zero exit status raises `ExitError`; the
last part of the error output is in `e.data.stderr`. When a panic of Go or Rust or a failed `assert`
of C or C++ stopped the program, the `ExitError` is at that line of your `.v2` file. (The numbers in the
error output are others, `main.rs:4:18` or `__v2_body:8`: they count the lines of what V2 made of the
block.)

### 11.5 The build cache

The first run of a compiled block compiles it (Rust, Zig and Go take a second or a few); later runs
load the cached library without touching the compiler, so a cached block keeps working even if the
compiler is gone. Changing the source, a local header it includes (`#include "x.h"` found beside the
including file or the `.v2` file, not through `-I` flags), the flags or a configured `program` rebuilds.
Updating a compiler rebuilds nothing: run `v2 cache clean` for that. The cache lives in your user
folder (`~/.v2/cache/build`), never inside the project. What wasn't used for 60 days goes when V2
builds something new; `v2 cache clean` empties it all.

Compiler errors are reported as a `BuildError` with line numbers pointing into your `.v2` file. An error
in another file (a header, a crate of yours, a library's template that the block uses wrongly) is at the
block's line that led there, and its message starts with its own place.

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
    @export roll
}
import roll from dice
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

| Language | Generated function for `@import mean from py.statistics`          |
| -------- | ---------------------------------------------------------------------- |
| C / C++  | `const char* mean(const char* args_json)` — returns `NULL` on error; `v2_last_error()` gives the message; the result stays valid until the next V2 call |
| Rust     | `fn mean(args_json: &str) -> Result<String, String>`                   |
| Zig      | `fn mean(args_json: [:0]const u8) error{V2}![:0]const u8` — on `error.V2`, `v2.lastError()` gives the message; the result stays valid until the next V2 call |
| Go       | `func mean(argsJSON string) (string, error)`                           |

See the example in [8.3](#83-compiled-code-calling-other-languages).

Inside compiled blocks `@import names from SELECTOR` works only in blocks that `@export`
something — a program-style block runs as a separate process and can't call
back into V2. Each imported name (its alias, if it has one) must be a valid identifier of the
block's language; rename it with `as` otherwise. Breaking these rules is a `SyntaxError`.

### 11.7 Limits

- A crash in native code (a bad pointer, an integer divided by zero, `abort()`) ends the whole V2
  process: native code is not sandboxed. V2 prints it as an uncaught `ForeignError` with the function
  V2 had called, its line and what happened, and the process ends by the signal (exit status 139 in a
  shell for a bad pointer); only a `try` around `parallel` catches it (below). A crash on a thread that
  the native code started ends the process without that report (in a copy, `parallel`'s error is then an
  `Error` that names the item and the signal). Native code that calls `exit()` ends V2 too.
- Exported functions run inside the V2 process, so `call_timeout` doesn't apply to them
  ([14](#14-project-file-v2toml)), and they don't see what V2 has read ahead of standard input: don't
  read it in them.
- A Zig panic (an integer overflow, an index out of bounds, `unreachable`, `@panic`) ends the
  program: Zig can't unwind, so V2 prints it as an uncaught `ForeignError` (`foreign_type`
  `"panic"`) at the call and exits with status 1; only a `try` around `parallel` catches it (below).
  Zig blocks build with `-O ReleaseSafe`, which keeps those checks; `flags = ["-O", "ReleaseFast"]` in
  `[lang.zig]` drops them.
- A Rust block is a release build, where an integer that overflows wraps without an error;
  `flags = ["-C", "overflow-checks=on"]` in `[lang.rust]` makes that a panic.
- A Go panic in a goroutine of your own that nothing recovers ends the program (Go's rule), and
  so does one in a Go block's package initialization (`var re = regexp.MustCompile(…)` with a
  bad pattern), when the program's Go library loads; `os.Exit` ends V2 as C's `exit()` does. A
  goroutine can't call V2: only the call V2 made, on its thread, can. A Go block may use cgo
  (`import "C"` after its preamble).
- Unions, the other types of C++'s library (`std::map`, `std::optional`, `std::pair`), a callback
  that takes a C++ reference or `std::string`, Rust `Option` (as a result too: return a `Result`, as
  `.ok_or("not found")` makes, or a value that means none), Zig optionals, Go maps, interfaces and
  channels, tuples, generic types (Zig's `anytype` and `comptime` parameters), in Rust, Zig and Go
  enums and strings inside structs (C and C++ take `const char*` there), and in Zig and Go strings
  inside lists are not supported as parameters; use JSON text.

**Surviving a crash.** A crash ends the process it is in, and [`parallel`](#311-builtins) calls its
function in a copy of the program, a process of its own. A call that may crash goes in there, and the
crash is an error that a `try` around `parallel` catches:

```v2
@c risky {
    int first(int n) {
        int *p = n > 0 ? &n : 0;
        return *p;
    }
    @export first
}
import first from risky

for n in [7, 0] {
    try {
        print(parallel([n], first)[0])
    } catch e {
        print(e.type, e.foreign_type, e.message)
    }
}
print("still here")
```

```text
7
ForeignError SIGSEGV first() crashed: it read through a null pointer
still here
```

Such a call takes less than a millisecond longer, and up to about 10 ms more for each gigabyte that the
program holds. What it changes, in V2's variables or in the library's memory, stays in the copy: only
its result comes back, and it must be data.

- A `try` inside the function that `parallel` calls doesn't see the crash, and its `finally` doesn't
  run. The first crash ends the whole `parallel`: to keep the results of other items, call
  `parallel([x], f)` for each, as above.
- `f` gets one item. For any other call, write a function around it: `parallel([0], _ => add(a, b))[0]`.
- Not every such mistake crashes. A write past the end of a list can go unnoticed or, rarely, leave the
  copy running for ever.
- A library that has started threads (OpenMP, a thread pool) can wait for ever in a copy, which has none
  of them. Call it in copies only, never in the program itself.
- `@go` functions don't run in a copy. A Go panic in the call itself (a nil pointer, an index out of
  range) is an error that `try` catches anyway; one in a goroutine of its own, a crash in cgo code, a
  stack overflow or concurrent writes to a map end the program.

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
  - `const void*`, `const unsigned char*` and `const char*` also take `bytes`, copied for the call in
    the same way: `c.write(1, data, len(data))`. The first two take a `str` too, whose length in
    bytes is `len(s.encode())`.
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

`extern` is trusted: a wrong declaration can crash the program, which V2 reports as it does a crash
in a compiled block ([11.7](#117-limits)). See [chapter 16](#16-security-and-trust).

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
  `ConvertError` that names it. `{}` is a struct of zeros. Field types are the parameter types above,
  structs included.
- A `char name[32]` field is a `str` (at most 31 bytes); any other array field, `int xs[4]`, a
  list of exactly that many items.
- `typedef` works as in C: `typedef struct { int x; int y; } point;`, then `point`. An enum is
  the integer type C gives it (an `int` while its values fit); with `as name`, its values are there by
  name: `enum color { RED, GREEN };`, then `name.GREEN`.
- Unions, bitfields, an `#if` around some of a struct's fields and packed or aligned layouts
  (`__attribute__((packed))`, `#pragma pack`) are refused where V2 needs the value. Behind a
  pointer, such a type is a native pointer, as is a struct whose fields V2 doesn't know.

### 12.2 Pointers: out-parameters and arrays

For a pointer to a type V2 knows (a number, a pointer, a struct), you can pass a **list**: V2 copies
its items into a C array for the call, and what C changed back into the list after it, unless the
pointer is `const`. One item makes an out-parameter, several an array; a dict passed for a pointer
to a struct is updated the same way, and so are lists and dicts passed for pointers inside them (a
list of lists for `int**`). A struct or array held by value inside them (an item of a list for
`point*`, a struct's field) becomes a new dict or list when C changes it. What C leaves alone stays
as it was (0.1 for a `float` is still 0.1), but an `int` given for a `double` is a `float` after the
call. `{}` for a pointer to a struct that C fills has all its fields after the call. The C copy lives
only during the call: a pointer into it that C returns or keeps is no good afterwards.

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
or a callback's argument, gives a `str` (or `null`). `p[a:b]` is a list of the items from `p[a]` to
before `p[b]`; on a `void*`, `char*` or `unsigned char*` it is `bytes`: `p[0:n].decode()` is a text of
`n` bytes. So a text that you must free is read as `p[0:c.strlen(p)].decode()`, from a function
declared `char*` or an out-parameter declared `void**`, and then `p` goes to the function that frees it.

```v2
extern "c" as c {
    struct lconv { char* decimal_point; char* thousands_sep; };
    struct lconv* localeconv(void);
}
print(c.localeconv().decimal_point)   // .
```

V2 can't check a pointer: reading past the end of what it points at, or through a pointer the
library has freed, can crash the program, as in C; V2 then prints the line that did it. V2 never
frees memory C gives it.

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
  call. One V2 function is the same C function each time it is passed for one C signature, so
  `remove_listener(f)` finds what `add_listener(f)` added, and reading it back gives the V2 function
  again.
- Where C wants a pointer back, it returns `null` or a native pointer: V2's copy of a `str` or a list
  would be gone when the callback returns. For a text, declare `char* strdup(const char* s)` and return
  `c.strdup("text")`.
- An error in it can't travel through C: C gets `0` (or NULL), the callback isn't called again
  during that call, and the error is raised when the call returns. The same for `exit(n)`.
- It runs on V2's thread, while V2 is in a call to that library. A call from another thread
  (a library's worker thread, a signal handler) stops the program with a message.

### 12.4 Variadic functions

A declaration ending in `...` takes extra arguments, each converted by its V2 type: an `int` as a
`long long` (so `%lld`), a `float` as a `double`, a `bool` as an `int`, a `str` as a `const char*`,
`bytes`, `null` and native pointers as pointers.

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
    const char* sqlite3_column_text(sqlite3_stmt* row, int column);   // the header has unsigned char
}
let db = [null]
let row = [null]
sq.sqlite3_open(":memory:", db)
sq.sqlite3_prepare_v2(db[0], "select ?1, 6 * 7", -1, row, null)
sq.sqlite3_bind_text(row[0], 1, "six times seven", -1, sq.SQLITE_TRANSIENT)   // SQLite keeps a copy
while sq.sqlite3_step(row[0]) == sq.SQLITE_ROW {
    print(sq.sqlite3_column_text(row[0], 0), sq.sqlite3_column_int(row[0], 1))   // six times seven 42
}
sq.sqlite3_finalize(row[0])
sq.sqlite3_close(db[0])
```

- An `extern` with `#include` needs `as name`: a header declares many names (a system one,
  hundreds), so they go under `name.` rather than into your scope.
- V2 runs the header through the C compiler it uses for `@c` blocks (`cc`, else `gcc` or `clang`,
  [chapter 5](#5-languages)), with the `.v2` file's folder searched for `"local.h"` headers
  (whatever the current folder), and keeps the result until a header changes. It gets the `flags` of
  `[lang.c]` too: `-I/usr/include/cairo` finds headers in a folder of their own.
- Every function the headers declare that the library has is bound; one it doesn't have is left
  out. Structs and typedefs come too. A declaration V2 can't read (a macro that only C can
  expand, a union) is skipped; write it out in the body if you need it, where it wins.
- Constants are there with the values C gives them: the names in enums, and each `#define` without
  parameters that is a number, a text or a pointer (`((void*)-1)`). An array's size in the body may be
  one. A number too large for V2's `int` (`SIZE_MAX`), one made with `sizeof`, and `INFINITY`,
  `HUGE_VAL` and `NAN` aren't there.
- Without a C compiler, the `extern` raises `LibraryError`, which says so.

### Errors

`LibraryError` (library not found — the message lists every place V2 looked — a declared function
not in the library, or a header that can't be read), `ConvertError` (an argument or result doesn't
fit), and a `SyntaxError` for a declaration V2 can't read (in an `extern` with a `#include` or
another `#` line, a `LibraryError` when the program reaches it).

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

- `{file}` is replaced with the temporary file's path. That file lives in V2's private temp folder,
  so a script that looks for files next to itself sees that folder: use paths relative to the
  working directory, or pass them in as block args.
- `ext` is the file's extension (default: the tag).
- Block args arrive as environment variables named `V2_ARG_<name>` (lists and dicts as JSON), each
  of 128 KB at most (Linux's limit): for more, pass a file's path. They are never pasted into the code.
- Error output is shown live. A non-zero exit status raises `ExitError`, with the last part
  of the error output in `e.data.stderr`.
- Processes the block starts in the background are stopped when the block finishes.
- The program's standard input is V2's, from where `input()` and the blocks before it stopped
  ([4.6](#46-output-and-input)).
- `run` languages can't `@export` or `@import` — they run and return output.

### 13.2 `adapter`: full import/export

An `adapter` is a small program that speaks V2's protocol (VEP) — the same protocol the built-in
Python and JavaScript languages use. A language with an adapter supports `@export`, `@import`,
block values and errors, plus whichever extras its adapter declares (module imports, handles,
named arguments, calls back into V2, which is how its blocks get standard input too); using an extra
it doesn't declare is a clear error.

```toml
[lang.rb]
adapter = "ruby adapters/v2_adapter.rb"   # relative to this v2.toml's folder
```

Relative paths in the command are resolved against the folder of the `v2.toml` that declares them:
the program when it contains a path separator, and a later word when it starts with `./` or `../`,
or when it names a file or folder that exists there (`adapters/v2_adapter.rb`). Custom blocks are
scanned by counting braces (4.2), so use the fence form when the code has unbalanced braces.

The protocol is specified in
[INTERNALS.md](https://github.com/SirOxygenFish/v2-language/blob/main/INTERNALS.md), with a
checklist of messages an adapter must handle. V2's own Lua language is such an adapter:
`src/adapters/lua.lua` in V2's repository is a complete example, in one file. To check yours, run
`cargo run --example vep_check -- kit.json -- ruby adapters/v2_adapter.rb` in a clone of the
repository (`tests/tools/vep_check.rs` says what `kit.json` holds).

### 13.3 Declaring a language in the script

A `lang` statement declares a custom language from V2 code, so a single `.v2` file can bring its
own languages without a `v2.toml`:

```v2
lang r { run: "Rscript {file}", ext: "R" }
lang rb { adapter: "ruby adapters/v2_adapter.rb" }

@r { cat("hello from R\n") }
```

- It takes the keys of a `[lang.<tag>]` table (`run`, `build`, `adapter`, `ext`, `startup_timeout`,
  `call_timeout`), written as a dict's entries, with the same rules. The values are expressions,
  evaluated when the statement runs: `lang r { run: [env("R_HOME") + "/bin/Rscript", "{file}"] }`.
  An unknown key, `adapter` with `run` or `build`, or none of the three, is a `SyntaxError`; a bad
  value is a `ValueError`.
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
folder); the folder where it is found is the **project root**. Without one, the script's folder is the
project root. One project serves the whole run: a `.v2` file imported from another folder uses the
script's `v2.toml`, venv and project root. A `v2.toml` that belongs to another user (not you or root) is
passed over, as anyone could put one in `/tmp`. `v2 doctor`'s `config file:` line shows which file was
used.

Every key is optional, except that a custom language needs `run`, `build` or `adapter`
([chapter 13](#13-custom-languages)). A built-in language's `program` replaces the one V2 finds: for
`ruby`, `java` and `cs` it is the whole command and must contain `{file}`; for the others it is the
program and its options, without `{file}`. A command is a string split into words (`"…"` and `'…'`
group) or an array of strings; `flags` is always an array. Relative paths are relative to the folder of
the `v2.toml`, and a `venv` or a command's first word that starts with `~` is in your home folder;
nothing else is expanded, `$HOME` included.

```toml
recursion_limit = 10000           # calls of V2's functions in progress at once (default 10000)

[lang.py]
# program = "/usr/bin/python3.12"  # skips auto-detection
startup_timeout = 30              # seconds to wait for its worker to start (default 30; 0 = no limit)
call_timeout    = 0               # seconds per call; 0 = no limit (default). Applies to workers,
                                  # run languages and compiled programs — not to in-process
                                  # compiled functions or extern calls, which can't be interrupted

[lang.c]
flags = ["-lz"]                   # link a library that @c blocks use, zlib here

[lang.rust]
flags = ["-C", "opt-level=3"]

[python]
venv = ".venv"                    # use this virtual environment
```

`recursion_limit` is a whole number from 1 to 1,000,000 and goes above the first `[section]`; one call
more is a `RecursionError`. Functions of other languages have limits of their own (Python's:
`sys.setrecursionlimit`). A recursion without an end meets any limit: raise it only for one that has
to go that deep. A program made by `v2 build` keeps the limit it was built with.

The calls in progress take memory, by what the function does: with 100,000 of them a script took 28 to
580 MB on my computer, a built program 3 to 310 MB. What each call keeps comes on top: 10,000 calls
that each hold the rest of a list (`f(xs[1:])`) or an error they caught (it holds its whole trace) took
0.4 to 1.9 GB, and ten times the calls take a hundred times that. A million calls can fill V2's stack
(4 GB) first, which the error then says; how deep that is differs between a script's first run and a
built program, which a script without blocks is from its second run on.

A call that runs past `call_timeout` raises `TimeoutError`. Only time spent in that language counts:
its clock stops while it waits on a V2 function or another language it called, and, in a language
with a worker, for standard input read in the language's own ways ([4.6](#46-output-and-input)), not
in a program that it started. For a language with a worker that stops the worker for the rest of the
run, so later uses of the language raise `LangCrashError`; stopping the worker also stops the
processes it started (a multiprocessing pool). For a request that may hang, use the language's own
timeout, which you can retry: `urlopen(url, timeout=5)`,
`fetch(url, { signal: AbortSignal.timeout(5000) })`.

`venv` names a virtual environment, a folder with a `pyvenv.cfg` (as `python -m venv` and `uv venv`
make). After an upgrade of the Python it was made with (3.13 to 3.14), make it again: V2 stops and
says so. `V2_LANG_PY` wins over it, and setting both `[python] venv` and `[lang.py] program` is a
configuration error.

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
script with such a name, write it as a path: `v2 ./doctor`.

| Exit code | Meaning                                                                  |
| --------- | ------------------------------------------------------------------------ |
| `0`       | success                                                                  |
| `1`       | uncaught error, or a `SyntaxError`; `v2 check` found an error; a run in which Python or JavaScript printed an error V2 couldn't raise (from a timer, a thread, a signal, a Promise nobody waits for) |
| `2`       | usage or configuration error                                             |
| `3`       | a required language is missing (uncaught `LangNotFoundError`)                 |
| `130`     | interrupted with Ctrl+C (`143` for SIGTERM, `129` for SIGHUP), as a shell shows it: v2 ends by the signal. What was printed is still written, but `finally` blocks and `atexit` don't run, and what the languages' open files still buffer is lost |
| `141`     | the output's reader went away (`v2 x.v2 \| head`): the run stops quietly |
| `101`     | internal error in V2 itself (a bug: please report it)                    |

`v2 doctor` exits 0 even when a language isn't ready (2 for a configuration error): to fail a CI step
without Python, test its summary, `v2 doctor | grep -q '^ready:.* py'`.

### 15.1 Building a program

`v2 build app.v2` compiles `app.v2` and every V2 file it imports into one executable, `app`, written
next to `app.v2` (replacing a file of that name; a script whose name doesn't end in `.v2` gets
`.bin` added, so `v2 build tool` writes `tool.bin`). `./app a b` then does what `v2 app.v2 a b`
does, on a machine without V2: the same output, the same errors with the same messages and traces,
the same exit codes. Error messages and traces name the source files as they were when you built it,
and quote their lines, which the program carries. An `import` that found no V2 file when you built it,
or one with a syntax error, fails in the program too, even if the file is there and right by then;
`v2 build` names each such `import` on stderr. `script_dir()` is the folder the program is in (in an
imported file, that folder plus where the file was from the script, `fixtures` or `../lib`), so files
you keep next to the program, in the same folders, are found the same way.

```text
$ v2 build hello.v2
built hello (1 file)
$ ./hello
Hello from V2!
```

It needs a C compiler: the one compiled blocks use (`cc`, else `gcc` or `clang`, or the program in
`[lang.c]` in v2.toml, [chapter 5](#5-languages)). The program runs on Linux, like V2, with a glibc
at least as new as the one you built on.

A program without blocks is plain V2: C and nothing else, from about 160 KB on, and it reads no
`v2.toml`.

A program with blocks, an `import` from blocks or packages, `extern`, a `lang` statement or
`has_lang` carries V2's runtime. Its V2 code is compiled like any built program's, and its blocks
and imports run as they do under `v2 app.v2`: `v2 build` writes a copy of the `v2` that built it,
with the program's compiled code and its source files after it (about 8 MB more), and that copy
runs the blocks. So for such a program:

- The languages of its blocks, and the packages they use, must be installed where it runs, as for a
  script: Python for `@py`, Node.js for `@js`. A language that isn't there is the same
  `LangNotFoundError` (exit 3). Your own `.py`, `.js` and `.lua` files must be next to the program,
  in the same folders. `--pack`, below, puts all of them in the program instead.
- Compiled blocks (`@c`, `@cpp`, `@rust`, `@zig`, `@go`) and the blocks of `build:` languages
  are compiled by `v2 build` and carried in the program, which needs no compiler where it runs. A
  language with both `run:` and `build:` is compiled here: `v2 app.v2` runs it with `run:`. The
  headers an `extern` reads with `#include` are read by `v2 build` too.
- A compiled language whose compiler `v2 build` doesn't find isn't built: `has_lang` is `false`
  for it, and its blocks raise the `LangNotFoundError` a run raises there. For a language that
  was built, `has_lang` is `true`.
- It reads the `v2.toml` in its own folder, or above it, as a script there would: a
  `[lang.<tag>]` table its blocks use must be there too, a `build:` one included. Only the
  `recursion_limit` is that of the build.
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
- A language that this run didn't start is packed from the list alone, or left out if the list has
  no lines for it. If one of its files is gone (after an update of Python, say), or its lines are
  all another program's, nothing is built, and the message says so: run it once with arguments that
  reach that language.
- `--pack=py` or `--pack=py,js` packs only those languages; the others must be on the machine. PyPy
  as `@py`, or LuaJIT as a language of your own, is packed like any other: they compile while the
  program runs. What `v2 build` compiles (`@c`, `@rust`, …) is in the program already.
- Read the `packed:` list before you give the program to someone: a file with a password that a
  block read is in it. It names your project's files, those that a link in the project leads to, and
  those in the folder of a language installed outside the system's folders (a folder in them with
  its number of files); files of `/usr`, `/opt` and the like are only counted.
- Not packed unless `app.packlist` names them, and listed under `not packed:`: files and folders
  given as arguments, files the run wrote, files from elsewhere on your computer (`/etc` and `/run`
  aren't listed), system libraries that `extern` or compiled blocks load, and other programs your
  blocks or `exec()` start, such as `git`. Those must be on the machine; so must `python3` when a
  block starts it by that name: start `sys.executable` (`process.execPath` in Node), which is the
  packed one.
- A program that a packed language starts finds the packed libraries first (`LD_LIBRARY_PATH`).
  One of the machine's own that fails with them runs with `env -u LD_LIBRARY_PATH git …`. A module the
  trial run found through `PYTHONPATH` or `NODE_PATH` isn't found: environment variables aren't packed.
- `packed:` gives the size of the files themselves. In the program they are compressed, to about
  half: on my computer a program with Python is 12 MB, one with Node.js 63 MB.
- The first start unpacks them to `~/.v2/cache/packed` (without a home folder, every start unpacks
  them to a temp folder); programs with the same packed files share a copy. The first start of a newer
  build removes the older one's, unless that is in use.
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

A program without blocks starts in under a millisecond, and is as fast as `v2 app.v2` from its
second run on, which runs such a program (["Is it fast?"](#faq) has numbers). Building takes under a
second the first time, when V2 compiles its runtime for your C compiler (kept in
`~/.v2/cache/build`), then a fraction of a second for a small script and a few seconds for 8,000
lines (the C is compiled in pieces, one per core: 3 to 5 seconds on my 16 cores). `v2 build` itself
exits 0 when it built the program, 1 for a syntax error, something it can't build, or a C compiler
that runs out of memory or disk space or has no C headers, 2 for a usage or configuration error, 3
when it finds no C compiler, and 101 when the C compiler refuses the code V2 made from your program:
that is a bug in V2, so please report it.

---

## 16. Security and trust

- **Running a `.v2` file runs all the code in it** — every block, in every language, with your
  user rights. V2 has no sandbox. Only run scripts you trust.
- `v2 check file.v2` only parses and checks the code; it runs nothing. `v2 doctor`, by contrast,
  runs toolchain commands — including ones a project's `v2.toml` configures — so don't run it on a
  project you don't trust.
- A run trusts some files near the script as much as the script itself: the nearest `v2.toml` in the
  script's folder or a folder above it (it can name the programs that run the blocks), the modules
  Python and Lua import from the script's folder, the folders of the `.v2` files it imports and the
  project root, the `node_modules` and `package.json` that Node finds in those folders and the
  ones above, and the libraries next to the script that a compiled block links
  ([11.1](#111-you-write-normal-functions)): they come before the system's of the same name. Apart
  from `v2.toml`, V2 doesn't check who owns them, so don't keep or run scripts under a folder other
  users can write to, such as `/tmp`. A program made by `v2 build` trusts the `v2.toml` and the
  libraries near itself in the same way.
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
  cannot put a finished build in the place of what a block's source makes.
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
import bonus from py.math_ops                // a local Python file
import mean from py.statistics               // Python's standard library

print(bonus(5))                              // 22
print(mean([10, 20, 30]))                    // 20

@py {
    from math_ops import bonus
    def py_bonus(x):
        return bonus(x)
    @export py_bonus
}

@py calculations {
    def py_square(x):
        return x * x
    @export py_square
}

import py_bonus from @py                     // all @py blocks
import py_square from calculations           // by label
import py_square as square from @py.calculations        // exact

@js {
    @import py_bonus from @py
    function js_bonus_twice(x) {
        return py_bonus(x) * 2;
    }
    @export js_bonus_twice
}

@js reports {
    @import py_bonus from @py
    @import py_square from @py.calculations
    function js_combo(x) {
        return py_bonus(x) + py_square(x);
    }
    @export js_combo
}

import js_bonus_twice from @js
import js_combo from reports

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
    @export monte_carlo_pi
}
import monte_carlo_pi from sim
print(monte_carlo_pi(10_000_000))
```

### 17.4 An npm package

```v2
import js.slugify as slugify                 // after `npm install slugify`; the package is a function
print(slugify("Hello World from V2"))        // Hello-World-from-V2

import kebabCase from js.lodash          // after `npm install lodash`
print(kebabCase("Hello World"))              // hello-world
```

### 17.5 Python calling back into V2

```v2
func progress(done, total) {
    print("${done}/${total}")
}

@py worker {
    @import progress from v2
    def process(items):
        for i, item in enumerate(items, 1):
            progress(i, len(items))
        return len(items)
    @export process
}
import process from worker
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
    @import greet from v2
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
    @export serve
}
import serve from web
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
              (with a catch, a finally or both; the NAME isn't a built-in error type, 3.9)
import      = "import" ( STRING "as" NAME | names "from" selector | package "as" NAME )
              (inside a block, its own line "@import" names "from" selector imports;
              "@import" in V2 code is a SyntaxError)
names       = item | "{" item { "," item } [ "," ] "}"
item        = ( NAME | KEYWORD | STRING ) [ "as" NAME ]     (a KEYWORD, and a STRING that is no
              NAME, need the "as" in V2 code, 6.2)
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

Keywords may still be used after a `.` (`h.from`, `result.in`), as a dict's keys, as argument names
and as names to import or export ([6.2](#62-import)).
`lang` is no keyword: it starts a statement only as `lang NAME {` (13.3), and is a name anywhere
else.

### Known limitations

- **Linux on 64-bit Intel/AMD (x86-64) only.** V2 doesn't build for ARM or other CPUs, and
  v0.1.0-alpha.2 was the last build for Windows and macOS.
- **Values cross between languages as copies or as handles** ([chapter
  9](#9-values-across-the-boundary)): one value can be at most 64 MiB, and nest at most 256 deep.
  V2's integers are 64-bit: a bigger Python integer arrives as a handle, which V2's operators work
  on, and a bigger JavaScript `BigInt` as one that they don't, so do that math inside the block. In
  JavaScript, a V2 integer from ±2⁵³ on is a `BigInt` (`x + 1` fails there: write `x + 1n`), and a
  whole number comes back as an integer (`2.0` as `2`).
- **A V2 function given to Python or JavaScript** can be called only while V2 is in a call to that
  language, on its main thread, and **JavaScript's event loop runs only then too**: a server, timer
  or socket in a `@js` block waits in between ([8.4](#84-rules)). What a Python thread prints in
  between shows at the next call to Python, or when the program ends.
- **A block's functions and classes can't go to another process** that `multiprocessing` starts with
  spawn or forkserver (the default from Python 3.14): put them in a `.py` file next to the script
  ([Python](#python--py)).
- **Each block has its own variables**, also in JavaScript: share them with `@export`. Each `@js`
  block is a JavaScript realm of its own, so what another block made isn't `instanceof Array` or
  `Error` there: test with `Array.isArray(x)` and `e.name`.
- **Programs a block starts print to standard error**, not standard output (`subprocess.run`,
  `os.system`, `child_process`), so `v2 x.v2 > out.txt` doesn't catch what they print. Capture
  their output in the block and print it, or run them with V2's own `exec(["git", "status"])`.
- **Output from Python, JavaScript and Lua blocks is text:** bytes that aren't UTF-8 come out as
  U+FFFD, so write binary data to a file.
- **`v2 check` runs nothing:** language tags, packages and the code inside blocks are checked when
  the script runs.
- **Ctrl+C and `exit(n)` stop at once:** `finally` blocks don't run, in any language. After
  `exit(n)` Python and Node.js run their exit handlers and Python's open files are flushed, but an
  `exit(n)` inside a call from JavaScript loses a stream's pending writes, as `process.exit()` does:
  use `fs.writeFileSync` there. Ctrl+C, or a kill such as `docker stop`, stops them on the spot:
  what an open file still buffers is lost, so close files as you go (`with open(...)` in each call).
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
by its full path (`~/.v2/bin/v2`). After a change of your login shell (to zsh or fish), log out and
in, then run the install command again: it sets up the shell that `$SHELL` names.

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
[Where packages come from](#where-packages-come-from).

**`NameError: name 'x' is not defined` from a block** (Python), or `x is not defined`
(JavaScript). Blocks don't see V2's variables, or each other's: pass `x` in, `@py(x) { ... }`, or
bring a function in from the block that has it, `@import x from label` ([6.2](#62-import)).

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
with `V2_INSTALL_DIR`. If an error says it of V2's cache folder, where compiled blocks run from, set
`HOME` to a folder that lets programs run.

**`Fatal process out of memory`, `memory allocation of … bytes failed`, or
`left V2 a smaller stack`.** A memory limit is set for this shell (`ulimit -v`, common on shared
servers). Plain scripts need little, but deep recursion needs about 300 MB (more with a higher
`recursion_limit`: at least 1.1 GB for 100,000 calls), and `@js` blocks about 1.2 GB, as Node.js
reserves that much when it starts. Raise the limit (`ulimit -v unlimited`, where that's allowed) or
ask the server's admin.

**A script hangs.** Press Ctrl+C: V2 stops it, and its Python and Node.js workers.

### FAQ

**Do I need Python or Node.js?** Only for the blocks and packages of that language. `v2 doctor`
says what's ready.

**Which Python and Node.js does V2 use?** The first suitable `python3`, `python` and `node` on your
PATH; `v2 doctor`, run in the script's folder, shows them. To pick one, name it in a `v2.toml` in your
project folder ([chapter 14](#14-project-file-v2toml)), or in the variable `V2_LANG_PY` or `V2_LANG_JS`
(`export V2_LANG_PY=/usr/bin/python3.12`):

```toml
[python]
venv = ".venv"                              # a virtual environment, or else:

[lang.py]
program = "/usr/bin/python3.12"
```

(one of the two: a venv and a program for Python together are an error).

V2 doesn't read `.python-version`, `.nvmrc` or `.tool-versions`. A version manager's shim on PATH
(pyenv, asdf, fnm) picks the version for the folder you run `v2` from, not the script's folder:
run `v2` from the project folder, or name the program in `v2.toml`.

**Does V2 run in WSL?** Yes: install it inside WSL as on any Linux.

**Do TypeScript blocks check my types?** No: `@ts` blocks run on Node.js with the types removed, so
`add("2", 3)` runs. Run `tsc` yourself for checking. [TypeScript](#typescript--ts) lists what doesn't
run (`enum` and a few others) and what to write instead.

**Does V2 leave files around?** No. Temporary files go to a private folder in your temp directory
and are removed when V2 exits (if V2 was killed, a later script that runs a block removes them);
caches live in `~/.v2/cache`. A run writes nothing to your project; `v2 build` puts the program, and
with `--pack` its `.packlist`, next to the script.

**Is a `.v2` file safe to run?** Like any script, it runs with your rights, every block in every
language: only run scripts you trust ([chapter 16](#16-security-and-trust)).

**Is it fast?** A built program is faster than Python and mostly faster than Node.js; a script's first
run is mostly faster than Python. I timed 24 programs (loops, sorting, lists, dicts, strings,
closures, JSON) on my machine, start-up taken off, against Python 3.14 (each program in its faster
form: as a script, or inside a function) and Node.js 24:

| | Python's time | Node.js's time |
| --- | --- | --- |
| a script's first run | 0.3 of it at the median, 1.1 times at worst | 2.1 times it at the median, 25 times at worst |
| a built program | 0.1 of it at the median, 0.4 at worst | 0.6 of it at the median, 4.7 times at worst |

The worst against Node.js is a loop that makes functions and drops them; the next worst takes 1.7
times its time.

A script's first run is on V2's interpreter, which compiles its functions and loops to machine code
as it goes. From the second run on, a script without blocks runs as a built program: after a run
that took more than about 50 ms, V2 builds it in the background with your system's C compiler (`cc`,
`gcc` or `clang`), as `v2 build` would, keeps the program in `~/.v2/cache/run`, and `v2 app.v2`
starts that one until the script, a file it imports or the project's `recursion_limit` changes. Its
output, errors and exit codes are the same. Scripts with blocks (or an `import` from a block or
package, `extern`, `lang` or `has_lang`), and every script on a system without a C compiler, stay on
the interpreter.

What crossing between languages costs, on the same machine:

| | |
| --- | --- |
| a call into Python, JavaScript or Lua, or back | 5 to 20 µs, also with a single CPU |
| a call into a compiled block or an `extern` function | 0.1 µs; with a list or dict in a built program 1 µs |
| a run of a `@py` or `@lua` block without `@export` | 20 to 40 µs |
| a run of a `@js` block without `@export`, which makes a new JavaScript realm | 0.3 ms |
| a line a block prints | 5 µs |

So pass a whole list in one call instead of calling once per item; in a loop, export a function from
a `@js` block and call it; build a long text in the block and print it once. A heavy number loop in a
script with blocks is faster in a compiled block (`@c`, `@zig`, `@rust`). A program runs on one core:
`parallel` ([3.11](#311-builtins)) spreads a list's items over all of them.

**Can blocks use async JavaScript?** Yes: a function that returns a Promise (an `async` function),
or a block whose value is a Promise, is awaited, and you get its result; a rejection is an error you
can catch. A block can't use `await` at its top level: end it with a Promise, or export an `async`
function. A V2 function that JavaScript calls (from a route handler, say) can't wait on async
JavaScript: write such handlers in JavaScript ([8.4](#84-rules)). The cookbook has [an HTTP
server](#176-an-http-server-in-a-javascript-block).

**How do I catch a V2 error in Python or JavaScript?** It arrives as a `V2Error`
(`except Exception as e`, `catch (e)`): `e.type` is its V2 type (`"ValueError"`), `e.message` its
text. Uncaught, it goes back to V2 as it was.

**What is `VEP/1` in `v2 --version`?** The version of the protocol V2 speaks with its Python and
Node.js workers, and with the adapters of other languages (13.2).

**Can I use another language, like R or the shell?** Yes: `@ruby`, `@java` and `@cs` work when that
language is installed (the block runs as a script, and what it prints is its value), and any other
language, a shell included, is one line at the top of the script (or a table in `v2.toml`):

```
lang sh { run: "bash {file}" }
let n = @sh { ls | wc -l }
```

Its block args arrive as `V2_ARG_<name>` environment variables. To `@export` and `@import` with
another language, it needs a small adapter program: [chapter 13](#13-custom-languages).

**Is there editor support?** Not yet: `.v2` files are plain text in any editor.
