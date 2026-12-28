# Examples

Short programs, each with its own reason to use V2. Every file ends with a run of it and what that
prints, and V2's tests run them, so it is what you get:

```bash
v2 examples/hello.v2
```

| Program                          | Shows                                                        | Needs                  |
| -------------------------------- | ------------------------------------------------------------ | ---------------------- |
| [hello.v2](hello.v2)             | V2 itself: text, lists, dicts, functions, loops              |                        |
| [life.v2](life.v2)               | the Game of Life, in V2 alone                                |                        |
| [todo.v2](todo.v2)               | a command line tool: arguments, files, JSON, exit codes      |                        |
| [parallel.v2](parallel.v2)       | a function called on all cores                               |                        |
| [clib.v2](clib.v2)               | functions of a C library, called without a wrapper           |                        |
| [shell.v2](shell.v2)             | a language of your own in one line: here the shell           |                        |
| [python.v2](python.v2)           | Python's library and its objects, and a Python block         | Python                 |
| [sqlite.v2](sqlite.v2)           | a database through a handle, and SQL that calls a V2 function | Python                |
| [sales.v2](sales.v2)             | a report from a CSV file, with Python and JavaScript         | Python, Node.js        |
| [mandelbrot.v2](mandelbrot.v2)   | a heavy loop in C                                            | gcc or clang           |
| [relay.v2](relay.v2)             | functions of four languages in one list, and a fifth's called | Python, Node.js, Lua, gcc or clang, Rust |

The [cookbook](../DOCS.md#17-cookbook) has more: an npm package, a loop in Rust, a web server.
