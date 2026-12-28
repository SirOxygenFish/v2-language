# V2

V2 is a small scripting language for gluing other languages together. One `.v2` file holds Python,
JavaScript, TypeScript, Lua, C, C++, Rust, Zig and Go code in blocks, and its functions call each
other across languages as if they were one program. V2 itself stays tiny: the libraries come from
Python, npm and the rest.

```v2
// `mean` comes from Python's standard library, `shout` from the JavaScript block.
import { mean } from py.statistics

@js text {
    function shout(s) { return s.toUpperCase() + "!" }
    @export { shout }
}
import { shout } from text

let marks = {ada: 95, grace: 82, linus: 60}
print(shout("the mean is ${mean(marks.values())}"))
```

```text
THE MEAN IS 79!
```

- [examples](https://github.com/SirOxygenFish/v2-language/tree/main/examples) has short programs to run and read: a command line tool, a report from a CSV
  file, SQLite, a heavy loop in C, the Game of Life.
- Ruby, Java and C# blocks run as scripts, [any other language](DOCS.md#13-custom-languages) can be
  added with a line, and [`extern`](DOCS.md#12-native-libraries-extern) calls C libraries.
- [`v2 build`](DOCS.md#151-building-a-program) makes one executable from a script, with the
  languages it uses in it if you like.
- It runs on Linux on 64-bit Intel/AMD (x86-64); on Windows, inside WSL. V2 is young: things can
  still change.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh | sh
```

It puts `v2` in `~/.v2/bin` and that folder on your PATH, so open a new terminal afterwards. It
needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 or later). [DOCS
2](DOCS.md#install) has the script's settings and installing by hand.

A script without blocks needs nothing else. For the others you need their language:

| For                                         | You need                                               |
| ------------------------------------------- | ------------------------------------------------------ |
| `@py` blocks, Python packages               | Python 3.10 or newer                                   |
| `@js` and `@ts` blocks, npm packages        | Node.js 22.13 or newer (but not 23.0 or 23.1)          |
| `@lua` blocks                               | Lua 5.4 or newer                                       |
| `@c` and `@cpp` blocks, `v2 build`          | gcc or clang (for C++, `g++` or `clang++`)             |
| `@rust`, `@zig`, `@go` blocks               | rustc and a C compiler; Zig 0.14 or newer; Go 1.21 or newer and a C compiler |

`v2 doctor` shows which of them V2 found, and what installs a missing one.

### Build from source

With Rust (stable, from [rustup.rs](https://rustup.rs)), a C compiler and `make`,
`git clone https://github.com/SirOxygenFish/v2-language`, then `cargo install --path .` in that
folder.

## First steps

**1. Plain V2.** Save this as `hello.v2`:

```v2
let name = "world"
print("Hello, ${name}!")
for i in 1..4 {
    print("${i} squared is ${i * i}")
}
```

Run it with `v2 hello.v2`. It prints:

```text
Hello, world!
1 squared is 1
2 squared is 4
3 squared is 9
```

**2. A Python block** (needs Python). Save this as `stats.v2`:

```v2
// Functions from Python's standard library, and one written in Python right here.
import { mean, median } from py.statistics

@py tools {
    def spread(xs):
        return max(xs) - min(xs)
    @export { spread }
}
import { spread } from tools

let data = [3, 8, 1, 9, 4]
print("mean ${mean(data)}, median ${median(data)}, spread ${spread(data)}")
```

Run it with `v2 stats.v2`. It prints:

```text
mean 5, median 4, spread 8
```

**3. A bit of everything** (needs Python). Save this as `tour.v2`:

```v2
// Functions, if/elif/else, lists, dicts and loops are V2's own.
func grade(score) {
    if score >= 90 {
        return "A"
    } elif score >= 75 {
        return "B"
    }
    return "keep going"
}

let scores = {ada: 95, grace: 82, linus: 60}
let passed = []
for name, score in scores {
    print("${name}: ${grade(score)}")
    if score >= 75 && name != "nobody" {
        passed.push(name)
    }
}
print(passed, len(passed), scores.get("bob") == null)

// A block sees only what you pass in, and is a value: its last expression.
let best = @py(scores) { max(scores, key=scores.get) }
print("best: ${best}")

// Errors from every language are caught the same way.
try {
    @py { 1 / 0 }
} catch e {
    print(e.type, e.foreign_type, e.message)
}
```

Run it with `v2 tour.v2`. It prints:

```text
ada: A
grace: B
linus: keep going
["ada", "grace"] 2 true
best: ada
ForeignError ZeroDivisionError division by zero
```

**4. One file to give away** (needs a C compiler):

```bash
v2 build --pack stats.v2
./stats
```

`stats` holds the program and the Python it uses, about 12 MB (63 MB with Node.js), and runs on
another x86-64 Linux computer that has neither V2 nor Python, if its glibc is at least as new as
yours. `--pack` runs the script once to see which files its languages need, and lists what went in:
read that list before you give the program to someone. Without `--pack`, the languages of its blocks
must be on the machine, except compiled ones (`@c`, `@rust`, …).

## Python and npm packages

V2 doesn't install packages: it uses those of the Python and Node.js that `v2 doctor` shows. In your
project folder:

```bash
npm install lodash                # then, in V2: import { chunk } from js.lodash
python3 -m venv .venv             # on Ubuntu and Debian, first: sudo apt install python3-venv
.venv/bin/pip install numpy       # then, in V2: import py.numpy as np
```

A file named `v2.toml` next to the script tells V2 about the Python environment:

```toml
[python]
venv = ".venv"
```

[DOCS 7](DOCS.md#7-importing-foreign-packages) has the rest: uv and conda, your own `.py` and `.js`
files, packages whose import name differs.

## Speed

The time V2 takes for 24 programs (loops, sorting, lists, dicts, strings, closures, JSON) on my
machine, start-up taken off, at the median and at worst:

|                            | Python 3.14's time         | Node.js 24's time            |
| -------------------------- | -------------------------- | ---------------------------- |
| a script's first run       | 0.3 of it, at worst 1.1 times | 2.1 times it, at worst 25 |
| a program from `v2 build`  | 0.1 of it, at worst 0.4    | 0.6 of it, at worst 4.7 times |

After a run of more than 50 ms V2 builds a script without blocks in the background, so its later
runs are as fast as a built program. A call from one language into another takes 5 to 20 µs: pass a
whole list, not one item per call. [DOCS](DOCS.md#faq) has more under "Is it fast?".

## Read more

- [DOCS.md](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md) is the whole language,
  from the first script to the cookbook. Coming from Python or JavaScript? [Chapter
  2](DOCS.md#coming-from-python-or-javascript) has a table of what each thing is called in V2. Stuck?
  See its [Troubleshooting](DOCS.md#troubleshooting), [FAQ](DOCS.md#faq) and [Known
  limitations](DOCS.md#known-limitations).
- [llms.txt](https://github.com/SirOxygenFish/v2-language/blob/main/llms.txt) is the language in a
  few hundred lines, for coding agents or as a quick refresher.
- [INTERNALS.md](https://github.com/SirOxygenFish/v2-language/blob/main/INTERNALS.md) says how it
  works, [ROADMAP.md](https://github.com/SirOxygenFish/v2-language/blob/main/ROADMAP.md) what's done
  and what's next, and
  [CONTRIBUTING.md](https://github.com/SirOxygenFish/v2-language/blob/main/CONTRIBUTING.md) how to
  build V2 and run its tests.

**Found a bug?** [Open an issue](https://github.com/SirOxygenFish/v2-language/issues/new/choose) with
the smallest script that shows it, what you expected, what happened, and the output of `v2 doctor`.

**Uninstall:** [DOCS 2](DOCS.md#uninstall) says what to delete.

V2 is under the [MIT license](https://github.com/SirOxygenFish/v2-language/blob/main/LICENSE).
