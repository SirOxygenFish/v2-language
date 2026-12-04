# V2

> **Alpha (0.1.0-alpha.2).** What's here works and is tested on Windows, macOS and Linux, but V2
> is young: things can still change, and some chapters of the docs aren't built yet
> ([Known limitations](#known-limitations)). Found a bug? [Tell us](#reporting-bugs).

V2 is a small scripting language for gluing other languages together. One `.v2` file holds
Python, JavaScript and TypeScript code in blocks, and its functions call each other across
languages as if they were one program. V2 itself stays tiny: the libraries come from Python and npm.

## What you need

- **V2:** a single program, `v2` (`v2.exe` on Windows). The install command below downloads it;
  you don't need Rust or anything else to install it.
- **Python 3.10 or newer**, only for `@py` blocks and Python packages.
- **Node.js 22.13 or newer** (but not 23.0 or 23.1), only for `@js` and `@ts` blocks and npm
  packages.
- **Lua 5.4 or newer**, only for `@lua` blocks (a full engine on Linux, a run engine elsewhere).

A script without those blocks needs only V2. The ready-made downloads are for Windows 10 and 11
(64-bit), macOS on Apple Silicon (M1 or newer), and 64-bit Intel/AMD Linux with glibc 2.35 or newer
(Ubuntu 22.04, Debian 12, Fedora 36 or later). On anything else,
[build it from source](#build-from-source).

## Install

### Windows

Open **PowerShell** (press Start, type `PowerShell`, press Enter), paste this line and press Enter:

```powershell
irm https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.ps1 | iex
```

It puts `v2.exe` in `%USERPROFILE%\.v2\bin` and adds that folder to your user PATH. `v2` works in
that window right away; windows that were already open need to be closed and opened again.

From **cmd.exe** or **Git Bash**, run the same line through PowerShell:

```text
powershell -ExecutionPolicy Bypass -c "irm https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.ps1 | iex"
```

Then open a new window: cmd, PowerShell and Git Bash all find `v2` there (Git Bash reads the
Windows PATH when it starts), but the window you ran it in doesn't.

### macOS and Linux

Open a terminal, paste this line and press Enter:

```bash
curl -fsSL https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh | sh
```

It puts `v2` in `~/.v2/bin` and adds that folder to your PATH in your shell's startup files
(it says which). Then open a new terminal. No `curl` (`curl: command not found`)? Install it
(`sudo apt update && sudo apt install curl` on Ubuntu and Debian), or use `wget`, if you have it,
instead. (As root, as in a container or a fresh WSL distro, leave out `sudo` in every command in
this README: such a system has none. It has no package lists yet either: run `apt update` once
before its first `apt install`.)

```bash
wget -qO- https://raw.githubusercontent.com/SirOxygenFish/v2-language/main/install.sh | sh
```

Settings for the install scripts (another folder, PATH left alone, an older release, an archive
you downloaded) and installing by hand are in [DOCS 2](DOCS.md#install).

### Build from source

You need Rust (stable, from [rustup.rs](https://rustup.rs)) and a C compiler: on Windows, Visual
Studio Build Tools with "Desktop development with C++"; on macOS, `xcode-select --install`; on
Linux, `sudo apt install build-essential` (or your distribution's equivalent). Then:

```bash
git clone https://github.com/SirOxygenFish/v2-language
cd v2-language
cargo install --path .
```

That puts `v2` in `~/.cargo/bin`, which rustup already put on your PATH.

### Check that it works

```bash
v2 --version
v2 doctor
```

`v2 doctor` shows whether Python and Node.js were found, with the command or the link that installs
whatever is missing (for Node.js on Linux it is a link, as distributions' own packages are often too
old: [DOCS, Troubleshooting](DOCS.md#troubleshooting) has the steps). Its last lines sum it up, for example
`ready: py, js, ts`. The install scripts put only `v2` on your computer; to read the whole
language's guide offline, DOCS.md is in the release archive, next to `v2`.

## Quickstart

Make a folder for the examples, go into it, and create the first file. In PowerShell:

```powershell
mkdir $HOME\v2-examples
cd $HOME\v2-examples
notepad hello.v2
```

Notepad asks whether to create `hello.v2`: say yes, paste the example, save and close. (Saving
from a new Notepad window adds `.txt` unless you choose "All files" under "Save as type".) On
macOS and Linux:

```bash
mkdir -p ~/v2-examples && cd ~/v2-examples
nano hello.v2
```

Paste, then Ctrl+O and Enter to save, Ctrl+X to quit (a bare system may have no `nano`:
`apt install nano`). Any plain-text editor works, as long as it saves UTF-8.

**1. Plain V2** (needs nothing else). Save this as `hello.v2`:

```v2
let name = "world"
print(f"Hello, ${name}!")
for i in 1..4 {
    print(f"${i} squared is ${i * i}")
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
// A function from Python's standard library, and one written in Python right here.
@import { mean, median } from py.statistics

@py tools {
    def spread(xs):
        return max(xs) - min(xs)
    @export { spread }
}
@import { spread } from tools

let data = [3, 8, 1, 9, 4]
print(f"mean ${mean(data)}, median ${median(data)}, spread ${spread(data)}")
```

Run it with `v2 stats.v2`. It prints:

```text
mean 5, median 4, spread 8
```

**3. A JavaScript block** (needs Node.js). Save this as `shout.v2`:

```v2
// A JavaScript function, called from V2 like any other.
@js text {
    function shout(s) { return s.toUpperCase() + "!" }
    @export { shout }
}
@import { shout } from text

print(shout("hello from javascript"))

// A block is also an expression: its last value comes back to V2.
let lengths = @js { ["one", "two", "three"].map(w => w.length) }
print(lengths)
```

Run it with `v2 shout.v2`. It prints:

```text
HELLO FROM JAVASCRIPT!
[3, 3, 5]
```

**4. Your own program** (needs Python). Save this as `tour.v2`:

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
    print(f"${name}: ${grade(score)}")
    if score >= 75 && name != "nobody" {
        passed.push(name)
    }
}
print(passed, len(passed), scores.get("bob") == null)

// A block sees only what you pass in: @py(name) { ... } or @js(name: value) { ... }.
let best = @py(scores) { max(scores, key=scores.get) }
print(f"best: ${best}")

// Errors from every language are caught the same way.
try {
    @py { 1 / 0 }
} catch (e) {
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

Coming from Python or JavaScript? [DOCS 2](DOCS.md#coming-from-python-or-javascript) has a table
of what each thing is called in V2, and the rest of the language in short.

`v2 check FILE` checks a script's V2 syntax, and the names it uses, without running it. The
[docs](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md) have the whole language:
[the host language](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md#3-the-host-language),
[blocks](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md#4-embedded-blocks),
[sharing functions](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md#6-sharing-functions-export-and-import),
[packages](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md#7-importing-foreign-packages)
and a [cookbook](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md#17-cookbook).

## Python and npm packages

V2 doesn't install packages: it uses the Python and Node.js that `v2 doctor` shows, with the
packages installed for them. A Python package is imported with `@import py.numpy as np` (or
`@import { mean } from py.statistics`), and a `helpers.py` next to the `.v2` file that imports it,
or in the project folder (where the `v2.toml` of the script you run is), is `py.helpers`, and a
`stages/clean.py` there is `py.stages.clean` (name yours unlike Python's own
modules, such as `json` or `numbers`: one Python serves the whole run, with one module per name,
and V2 says so when another came first). One project serves the run, too: a `.v2` file imported
from another project uses your script's `v2.toml`, venv and project folder, and only its own
folder is added for its `.py` files (npm packages are still found from each `.v2` file's own
folder upward, as Node does). The name you `pip install` isn't always the one you import: PyYAML is
`py.yaml`, opencv-python `py.cv2`, beautifulsoup4 `py.bs4`, Pillow `py.PIL`.

- **npm:** in your project folder, `npm install lodash` (in a Windows PowerShell that blocks
  `npm`, `npm.cmd install lodash`; in WSL, check that `type -P npm` names Linux's npm, as the
  Windows PATH that WSL adds can bring Windows' npm), then
  `@import { chunk } from js.lodash`. Names with other characters are quoted (`js."date-fns"`,
  `js."@scope/pkg"`), a default export is `@import { "default" as dayjs } from js.dayjs`, Node's
  own modules are `js.fs`, `js.path` and so on, and a file of your own next to the script is
  `@import { f } from js."./helpers.js"` (a TypeScript one, `ts."./helpers.ts"`; `js.helpers`,
  without `./`, means an npm package named helpers). If that file uses `import` or `export`
  and the folder has a `package.json` that says `"type": "commonjs"` (what `npm init` writes since
  npm 11), it needs `"type": "module"` there, or the extension `.mjs` (`.mts`). A function
  imported by name brings none of its own properties: for `dayjs.extend` or lodash's `_.chunk`,
  import the module itself, `@import js.dayjs as dayjs`. For an ES module imported whole, what
  its default export holds is under `.default`: `chalk.default.red("x")`. `js.lodash` loads a
  package the way `require()` does (a package with separate `import` and `require` builds gives
  its `require` one), and once per run, like a Python module: a script in another folder with its
  own copy in its `node_modules` gets the first one too, and V2 says so.
- **Python on Windows:** `py -m pip install numpy`. If `v2 doctor` shows another Python, use its
  path, with `&` in front in PowerShell: `& "C:\Program Files\Python313\python.exe" -m pip install
  numpy`. For a virtual environment: `py -m venv .venv`, then
  `.venv\Scripts\python -m pip install numpy`, and a file named `v2.toml` next to your script
  that says which venv to use, two lines: `[python]`, then `venv = ".venv"` (as shown below).
- **Python on Linux and macOS:** the system's and Homebrew's Python refuse `pip install` outside a
  virtual environment ("externally-managed-environment"). On Debian and Ubuntu, apt's `python3-<name>`
  packages (`sudo apt install python3-requests`) work with the system Python and need no `v2.toml`;
  for others, make a virtual environment in your project folder:

  ```bash
  python3 -m venv .venv          # on Ubuntu and Debian, first: sudo apt install python3-venv
  .venv/bin/pip install numpy
  ```

  and tell V2 to use it with a file named `v2.toml` next to your script (V2 uses the nearest
  `v2.toml` in the script's folder or a folder above it; `venv` names the folder, not its
  `python`):

  ```toml
  [python]
  venv = ".venv"
  ```

  (Activating it, `source .venv/bin/activate`, before running `v2` works too.)
- **uv:** `uv add numpy` in your project (or `uv venv`, then `uv pip install numpy`), and the same
  `v2.toml` (`[python]`, then `venv = ".venv"`); or run `uv run v2 main.v2`. uv's venvs have no
  pip: install with `uv add` or `uv pip install`.
- **conda (Anaconda, Miniconda):** run `v2` where the environment is activated
  (`conda activate sales`): V2 finds its `python` first on `PATH`, as for an activated virtual
  environment. Or name that Python in `v2.toml`, without `venv`, which is for virtual
  environments only: `[engines.py]` and `command = ['C:\Users\you\miniconda3\envs\sales\python.exe']`
  (single quotes keep the backslashes). Activated is the safer way: some conda packages find
  their DLLs through what activation puts on `PATH`. A `conda run` command needs
  `--no-capture-output` after `run`, as V2 talks to Python over its input and output:
  `command = ["conda", "run", "--no-capture-output", "-n", "sales", "python"]`.

Python and Node.js start when the script first needs them, and then every package a file imports
from that language loads, in order: at the first call of an imported name (for
`@import py.numpy as np`, the first use of `np.something`), not at the `@import` lines. Once that
language runs, a later `@import` loads its package at its own line. A name used
as a value (`let f = mean`, `print(mean)`) loads its package at its `@import` line instead. What a
package prints when it loads, and the error for a misspelled package name, come at that point.

## Known limitations

- **Not built yet:** C, C++ and Rust blocks (`@c`, `@cpp`, `@rust`) on Windows and macOS (they
  work on Linux).
- **Ready-made downloads** exist for the three computers listed above, and aren't code-signed;
  others, Intel Macs included, build from source.
- **Values cross between languages as copies or handles:** numbers, strings, lists and dicts are
  copied; anything else is a handle that works only in its own language (`to_v2(h)` makes plain
  data). Blocks don't see V2's variables (pass them in) and can't read standard input.
- **A V2 function given to Python or JavaScript** can be called only while V2 is in a call to
  that language, on its main thread: not from a helper thread or a timer.
- **Ctrl+C and `exit(n)` stop at once:** `finally` blocks don't run, in any language.
- **No REPL, no package manager of its own, no editor plugins.** It's an alpha: syntax and
  behavior may still change before 0.1.0.

The whole list, with the details, is in [DOCS](DOCS.md#known-limitations). Stuck? See its
[Troubleshooting](DOCS.md#troubleshooting) and [FAQ](DOCS.md#faq).

## Uninstall

1. Delete the folder `.v2` in your home folder (`%USERPROFILE%\.v2` on Windows): it holds V2's
   caches, and V2 itself unless you installed with `V2_INSTALL_DIR`. If you did, also delete just
   `v2` (`v2.exe`, and a `v2.exe.old` if there is one) from that folder, not the folder. If V2
   was ever killed, also delete the `v2-…` folders it left in your temp folder (`%TEMP%` on
   Windows, `/tmp` or `$TMPDIR` elsewhere).
2. Take it off your PATH. Windows: Settings, search "Edit environment variables for your account",
   select `Path`, delete the `.v2\bin` entry. macOS and Linux: in each startup file `install.sh`
   changed (`~/.bashrc`, `~/.profile` or `~/.bash_profile`, `~/.zshenv`; `grep -ls 'added by
   install.sh' ~/.bashrc ~/.profile ~/.bash_profile ~/.zshenv` lists them), delete the line
   `# V2 (added by install.sh)` and the line under it (and `~/.zshenv`, if that leaves it empty);
   with fish, delete
   `~/.config/fish/conf.d/v2.fish` (under `$XDG_CONFIG_HOME` instead, if you set it).

## Reporting bugs

[Open an issue](https://github.com/SirOxygenFish/v2-language/issues/new/choose) and pick "Bug
report". Include the smallest script that shows the problem, what you expected, what happened,
and the output of `v2 doctor` (it includes V2's version and your system).
[CONTRIBUTING.md](https://github.com/SirOxygenFish/v2-language/blob/main/CONTRIBUTING.md) explains
how to build V2 and run its tests.

## Read more

- [DOCS.md](https://github.com/SirOxygenFish/v2-language/blob/main/DOCS.md): the language, from
  the first script to the cookbook
- [llms.txt](https://github.com/SirOxygenFish/v2-language/blob/main/llms.txt): the language in a
  few hundred lines, for coding agents (or a quick refresher)
- [INTERNALS.md](https://github.com/SirOxygenFish/v2-language/blob/main/INTERNALS.md): how it
  works, for contributors
- [ROADMAP.md](https://github.com/SirOxygenFish/v2-language/blob/main/ROADMAP.md): what's done and
  what's next

V2 is under the [MIT license](https://github.com/SirOxygenFish/v2-language/blob/main/LICENSE).
