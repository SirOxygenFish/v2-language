/* What a built program with blocks and the V2 runtime it carries call of each other (INTERNALS
 * 23.6). `build/carried.rs` has the same two structs.
 *
 * Values cross copied, as tagged bytes (host.c's X_* nodes; carried.rs's `Enc` and `Dec`): an
 * answer in a buffer that its sender allocates with malloc and its receiver frees, a call's
 * arguments in the caller's own, read during the call. A handle and a function of a block stay in
 * the runtime, and a V2 function stays in the program: each crosses as an id. */
#ifndef V2HOST_H
#define V2HOST_H

#include <stddef.h>
#include <stdint.h>

typedef struct V2Buf {
    uint8_t *p;
    size_t n;
} V2Buf;

/* Where in the V2 code an operation is: the place of its error. `file` is the runtime's id of
 * the file. */
typedef struct V2At {
    uint32_t file, line, col;
} V2At;

/* A null, bool, int, float, str or host value that crosses as it is (`V2Host.plain`). */
typedef struct V2Plain {
    uint64_t x; /* its X_* node; X_WROTE: it is in the buffer */
    union {
        int64_t i;
        double f;
        const char *p;
        uint64_t id;
    };
    size_t n; /* a str's length */
} V2Plain;

/* What the program calls. One with an `out` returns 0 with the value in *out, 1 with the error in
 * *out, or 2 when exit() ran in a V2 function called meanwhile, the code in *out. `id` names a
 * value the runtime keeps for the program until `release`. */
typedef struct V2Host {
    /* A block with args is reached (12.1): what comes before they are evaluated (true, or false
     * when the reach is over), then the block with them (a list). */
    int (*block_begin)(uint32_t file, uint32_t offset, V2Buf *out);
    int (*block)(uint32_t file, uint32_t offset, const uint8_t *args, size_t n, int want_value, V2Buf *out);
    /* One of its args failed with `err`: the error the block keeps, and to raise (always 1) */
    int (*block_failed)(uint32_t file, uint32_t offset, const uint8_t *err, size_t n, V2Buf *out);
    /* `import … from` (13.4) at file offset `offset`: the values of its local names, a list */
    int (*import)(uint32_t file, uint32_t offset, V2Buf *out);
    /* A function of the runtime whose method `name` is called: what the run reaches instead (a
     * waiting import settled, an imported class's object), or its error for a function's method */
    int (*follow)(uint64_t id, const char *name, size_t name_len, V2At at, V2Buf *out);
    /* f(args), or h.method(args) in one round trip; args: [positional, [[name, value], …]] */
    int (*call)(uint64_t id, const char *method, size_t method_len, const uint8_t *args, size_t n, V2At at, V2Buf *out);
    /* f(args) as they are, for a function of a compiled block or an `extern`: its result in *got or *out. -1: f is
     * another one, and nothing was called */
    int (*plain)(uint64_t id, const V2Plain *args, int n, V2At at, V2Plain *got, V2Buf *out);
    /* h.name (attr) or h[key]; and their assignments, with [key, value] */
    int (*get)(uint64_t id, int attr, const uint8_t *key, size_t n, V2At at, V2Buf *out);
    int (*set)(uint64_t id, int attr, const uint8_t *pair, size_t n, V2At at, V2Buf *out);
    int (*len)(uint64_t id, V2At at, V2Buf *out);
    int (*str)(uint64_t id, V2At at, V2Buf *out);
    int (*to_data)(uint64_t id, V2At at, V2Buf *out);
    /* for … in h: [iterator, whether h is a mapping]; then an iterator's next [items, done] */
    int (*iter)(uint64_t id, int pairs, V2At at, V2Buf *out);
    int (*next)(uint64_t id, V2At at, V2Buf *out);
    int (*eq)(uint64_t a, uint64_t b);
    void (*release)(uint64_t id);
    /* End the process at once with `code`, as when the output's reader went away (6.5): the
     * languages stopped, no `bye`, the run folder removed. Doesn't return. */
    void (*stop)(int code);
    /* Before the program writes to stdout: what a compiled block or an `extern` function left in
     * its own stdout buffer goes first (16.7). 0, EPIPE, another errno, or -1: a compiled
     * block's own stdout stream failed. */
    int (*flush_native)(void);
    /* Set by an interrupt (6.5): from then on the program runs no catch or finally, prints no
     * diagnostic and touches no file; where it would, it calls `stopped`, which doesn't return. */
    const volatile unsigned char *interrupted;
    void (*stopped)(void);
    /* input(echo: false): 1 turns the terminal's echo off (1 if it did: stdin is one), 0 back on;
     * the runtime's Ctrl+C and Ctrl+Z paths then put the terminal back as in a run (6.5). */
    int (*echo)(int off);
    /* The last byte written to stdout or stderr, and to stderr alone, whichever side wrote it
     * (2.4's line break before a report). */
    volatile unsigned char *last_byte, *last_err_byte;
    /* When either side last wrote stdout (CLOCK_MONOTONIC seconds): what a print holds for 100 ms
     * counts from there, as in a run's one `Out` (5.10). */
    volatile double *wrote_at;
    /* What script_dir() starts from, when not the program's own folder: in a trial run of
     * `v2 build --pack` the script's. Else NULL. */
    const char *dir;
} V2Host;

/* What the runtime calls, filled in by v2_carried. `fn` names a V2 function the runtime holds
 * until `release`. */
typedef struct V2Prog {
    /* fn(args), args as for V2Host's call, called from `at`: 0, 1 or 2 as there */
    int (*call)(uint64_t fn, const uint8_t *args, size_t n, V2At at, V2Buf *out);
    void (*release)(uint64_t fn);
    /* The V2 calls in progress, and call i of them from the innermost: its function's name (NULL
     * for a file's top level) and where it was called from. */
    int (*depth)(void);
    void (*frame)(int i, const char **name, size_t *name_len, const char **file, size_t *file_len, int *line);
    /* What a name is where the block being run is: 0 nothing, 1 the builtin of that name, 2 a
     * func, 3 a function or an object of a language, 4 another variable, 5 a native pointer. */
    int (*name)(const char *name, size_t n);
    /* A file's top-level name by now (13.6): 0 not declared (yet), 1 a variable, 2 a constant,
     * its value in *out. `file` is the runtime's id of the file. */
    int (*top)(uint32_t file, const char *name, size_t n, V2Buf *out);
    /* What input() has read of stdin and not given out (5.10): at most `most` bytes of it, taken, their
     * place in *p, good until the program reads on; n bytes that come next, before what is left; and a file's
     * position put back to it: whether the descriptor gives what comes next. */
    size_t (*stdin_take)(size_t most, const uint8_t **p);
    void (*stdin_give)(const uint8_t *p, size_t n);
    int (*stdin_settle)(void);
} V2Prog;

/* The program, run on the calling thread, whose stack has `stack` bytes: its exit code, and in
 * *early whether exit() or an uncaught error ended it. */
int v2_carried(const V2Host *host, V2Prog *prog, int argc, char **argv, size_t stack, int *early);

#endif
