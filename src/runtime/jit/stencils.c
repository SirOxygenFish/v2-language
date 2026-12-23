// V2's machine code stencils (INTERNALS 5.13). gen.py compiles this file with clang and writes
// stencils.rs: each function's machine code and its holes (relocations against the _JIT_*
// symbols), which jit/mod.rs patches when it copies the stencils of a code's ops one after
// another. Never build this into V2 itself.
//
// A stencil does one VM op on V2's registers. Its fast path does only what it can finish: the
// tags are checked first, an int op's overflow before any write, and a register is written only
// over a value that needs no drop. Anything else goes to `op_step`'s path: the VM's own code runs
// that op (`st->step`), and machine code goes on wherever the VM says. Values move in 8-byte
// words (-mgeneral-regs-only): a 16-byte copy read back in halves stalls on store forwarding.
#include <stddef.h>
#include <stdint.h>

// A register: an Option<Value>, 24 bytes. Its tag is the word at offset 0 (`Value` is `repr(u64)`); an int's,
// a float's or a bool's payload is at offset 8. jit/mod.rs checks that layout and these tags at
// start, or makes no machine code.
typedef struct { uint64_t w[3]; } Reg;
enum { T_NULL, T_BOOL, T_INT, T_FLOAT, T_STR, T_BYTES, T_LIST, T_DICT, T_FUNC, T_NONE = 0xff };

typedef struct St St;
#define PN __attribute__((preserve_none))
typedef PN int64_t Fn(Reg *r, St *st);

// A call site's cache (jit/mod.rs `Cache`): the compiled function it last saw, by its declaration's
// `Rc` allocation (none is at address 0), valid while the epoch hasn't moved (compiled code was freed
// since, so its address may hold another's; or machine code gave up). `made` is what `Prep` counts;
// the rest is what `Call` needs: the callee's machine code, code, window, and its machine code's run
// count.
typedef struct {
    uint64_t decl, epoch, made;
    void *entry;
    const void *code;
    uint64_t nregs;
    uint64_t *runs;
} Cache;

// A compiled call in progress (vm.rs `Activation`, whose offsets Rust checks against these).
typedef struct {
    const void *code;
    uint64_t base;
    const void *captured;
    uint32_t pc, calls_at, site;
    uint16_t f, dst;
} Act;

// What is left of a `for` loop's snapshot (vm.rs `Items`, whose offsets Rust checks against these; the
// first field of its loop's state): values, or a dict's keys, each before its value (`pairs`).
typedef struct {
    Reg *at, *end;
    int64_t i;
    uint64_t pairs;
} Items;

// The state machine code shares with interp/machine.rs (`St`, repr(C)): the window's first
// register, the op a step runs, and the Rust helpers. Rust keeps `r` current after every helper.
struct St {
    Reg *r;
    uint64_t pc;
    void *(*step)(St *);
    // The collector's counters (5.1): made values, scope exits, the made values from which leaving a
    // scope is Rust's (`Gc::at`).
    uint64_t *made;
    uint32_t *ticks;
    const uint64_t *gc_at;
    // `Leave` when the collector has work (all of `leave_registers`), and registers emptied
    // from one that needs a drop on (`empty_registers`). Zero only after a panic.
    uint64_t (*leave)(St *, uint64_t, uint64_t);
    uint64_t (*empty)(St *, uint64_t, uint64_t);
    // An outer name's op (5.12), the VM's fast case: done (non-zero) or nothing changed.
    uint64_t (*env_get)(St *, uint64_t, uint64_t, uint64_t);
    uint64_t (*env_set)(St *, uint64_t, uint64_t, uint64_t);
    uint64_t (*cenv)(St *, uint64_t, uint64_t, uint64_t, uint64_t);
    // `Ret` and `RetNull` (register 0xffff): null, nothing done; 1, the run's result set; else
    // the caller's machine code to go on with.
    void *(*ret)(St *, uint64_t);
    // `Prep` (f, argc, cache) and `PrepEnv` (f, hops, index, argc, cache): done (the cache
    // filled when the callee can be), or nothing changed.
    uint64_t (*prep)(St *, uint64_t, uint64_t, Cache *);
    uint64_t (*prep_env)(St *, uint64_t, uint64_t, uint64_t, uint64_t, Cache *);
    // `Call` (dst | f << 16 | argc << 32, site | op << 32, cache, where the caller goes on): the
    // machine code to go on with; null, nothing changed; 1, the run's result set.
    void *(*call)(St *, uint64_t, uint64_t, Cache *, void *);
    // The running code, its window's first register (a number), its frame chain (an `*const Env`).
    const void *code;
    uint64_t base;
    const void *captured;
    // The activations below the run's own; the call records below them all (constant while
    // machine code runs); the depth a call may reach (5.9's two limits in one).
    uint64_t floor, calls_at, depth_limit;
    const uint64_t *epoch;
    // The VM's (vm.rs `Vm`): its depth, the top of its register stack, the registers' vector and
    // the activations' (where each keeps its pointer and length), and where each activation that
    // machine code made goes on in its caller, by its index.
    uint64_t *depth, *top;
    Reg *const *regs;
    const uint64_t *regs_len;
    Act *const *frames;
    uint64_t *frames_len;
    const uint64_t *frames_cap;
    void **rets;
    // Set once an interrupt came (process.rs `INTERRUPTED`, an atomic bool).
    const uint8_t *interrupted;
    // `Bin`, `BinI`, `JumpCmp`, `JumpCmpI` on numbers, one of them a float, that can't fail: 1,
    // done; 2, done and the jump taken; 0, nothing done.
    uint64_t (*num)(St *, uint64_t);
    // The strings of one ASCII character, by the character; two long strings known to be all ASCII, by
    // their text's address (strings.rs `CharCache`, which holds them, so that the address stays theirs).
    const Reg *chars;
    const uint64_t *ascii;
    // The value of a dict (a register) for a key (another, a string): null when it isn't there or the
    // dict is in use. Changes nothing.
    Reg *(*find)(St *, const Reg *, const Reg *);
    Reg *(*set_key)(St *, Reg *);
    // The vector of the loops in progress (vm.rs `IterState`), as the registers'.
    const char *const *iters;
    const uint64_t *iters_len;
};
// machine.rs checks the same offsets of its `St`, jit/mod.rs those of its `Cache`.
static_assert(offsetof(St, call) == 14 * 8 && offsetof(St, code) == 15 * 8 && offsetof(St, floor) == 18 * 8);
static_assert(offsetof(St, epoch) == 21 * 8 && offsetof(St, depth) == 22 * 8 && offsetof(St, frames) == 26 * 8);
static_assert(offsetof(St, rets) == 29 * 8 && offsetof(St, num) == 31 * 8 && sizeof(St) == 38 * 8);
static_assert(offsetof(Cache, made) == 16 && offsetof(Cache, entry) == 24 && offsetof(Cache, nregs) == 40 && sizeof(Cache) == 56);

// Operand holes: their "addresses" are the values patched in. Weak, so the compiler can't take
// them for non-zero (an address of a defined object is never null): a flag or offset may be 0.
#define HOLE_DECL extern char __attribute__((weak))
HOLE_DECL _JIT_A[], _JIT_B[], _JIT_D[], _JIT_IMM[], _JIT_IMM2[], _JIT_PC[], _JIT_N[];
// Where a frame keeps its slots (env.rs `frame_layout`): its parent's offset (an `Option<Env>`),
// its slots' borrow flag (negative: mutably borrowed) and the pointer and length of their vector;
// a slot's size, its value's offset (an empty one's has no value's tag), and its constant flag's.
HOLE_DECL _JIT_FR_PARENT[], _JIT_FR_KEPT[], _JIT_FR_FLAG[], _JIT_FR_PTR[], _JIT_FR_LEN[], _JIT_SLOT_SIZE[], _JIT_SLOT_VALUE[], _JIT_SLOT_CONST[];
// Where a list's `Rc`'s allocation keeps its items' borrow flag (negative: mutably
// borrowed) and their vector's pointer and length (jit/mod.rs `ListLayout`). An item is a register's
// size, its tag where a register's is.
HOLE_DECL _JIT_LI_FLAG[], _JIT_LI_PTR[], _JIT_LI_LEN[], _JIT_LI_CAP[];
// A string's: its payload an `Rc`'s pointer and the text's length in bytes; or 0 and the pointer of
// one that `+=` grew, where its text's pointer, length and capacity and its count of chars are
// (`GrownLayout`).
HOLE_DECL _JIT_GR_PTR[], _JIT_GR_LEN[], _JIT_GR_CAP[], _JIT_GR_CHARS[];
// A dict's, the same way, and its entries (`DictLayout`): their size, and in one its key's `Rc`'s
// pointer and its value, a register's size (a removed entry's has no value's tag).
HOLE_DECL _JIT_DI_FLAG[], _JIT_DI_PTR[], _JIT_DI_LEN[], _JIT_DI_SIZE[], _JIT_DI_KEY[], _JIT_DI_VALUE[];
// Whether a key of it ever had a dict method's name (`DictMap::may_name`), a byte.
HOLE_DECL _JIT_DI_NAMED[];
// An `Rc`'s value is 16 bytes into its allocation, after the counts (strong first): jit/mod.rs
// checks it.
#define RC_VALUE 16
// Code holes: the next op, a jump's target, this op's slow path (op_step's copy for it).
extern Fn _JIT_CONTINUE, _JIT_JUMP, _JIT_SLOW;

#define HOLE(h) ((intptr_t)(h))
#define U(h) ((uint64_t)HOLE(h))
// An immediate: 32 bits, signed (jit/mod.rs patches a negative one as its two's complement).
#define IMM ((int64_t)(int32_t)HOLE(_JIT_IMM))
#define IMM2 ((int64_t)(int32_t)HOLE(_JIT_IMM2))
#define REG(h) ((Reg *)((char *)r + HOLE(h)))
#define TAG(p) (*(uint8_t *)(p))
// `p` holds nothing (any more).
#define EMPTY(p) ((p)->w[0] = ~0ull)
#define INT(p) (*(int64_t *)((char *)(p) + 8))
#define IS(p, t) (TAG(p) == (t))
// A value that needs no drop: none, null, a bool, an int, a float.
#define PLAIN(p) ((uint8_t)(TAG(p) + 1) <= T_FLOAT + 1)
#define NEXT [[clang::musttail]] return _JIT_CONTINUE(r, st)
#define JUMP [[clang::musttail]] return _JIT_JUMP(r, st)
#define SLOW [[clang::musttail]] return _JIT_SLOW(r, st)
// A temporary operand is moved out when read (5.12): its register emptied. Whether an operand is
// a temporary is known when the machine code is made: a stencil for each case (`_t` names).
#define FORGET(h, temp) do { if (temp) EMPTY(REG(h)); } while (0)

// 64-bit holes (an absolute relocation, `movabs`): a helper's, a constant's, a cache's address.
// The Rust helper that does this op as the VM does it (machine.rs `helper`: null, on to the next op;
// 1, machine code leaves; else the machine code to go on with).
typedef void *Op(St *, uint64_t);
static inline Op *vm_op(void) {
    Op *f;
    __asm__("movabsq $_JIT_OP, %0" : "=r"(f));
    return f;
}
static inline const Reg *konst(void) {
    const Reg *k;
    __asm__("movabsq $_JIT_K, %0" : "=r"(k));
    return k;
}
// A value whose payload is its `Rc`'s pointer, the strong count first there: a copy is its words
// and one more on the count (strings, bytes, lists, dicts, functions). The pointer is the word at
// offset 8, or at 16 where that is 0 (a string that grew: both kinds of string have one tag).
static inline int rc_kind(const Reg *p) { return (uint8_t)(TAG(p) - T_STR) <= T_FUNC - T_STR; }
static inline void count_up(uint64_t w1, uint64_t w2) { *(uint64_t *)(w1 ? w1 : w2) += 1; }
static inline int64_t *count(const Reg *p) { return (int64_t *)(p->w[1] ? p->w[1] : p->w[2]); }

static inline void put_int(Reg *d, int64_t x) {
    d->w[0] = T_INT;
    d->w[1] = (uint64_t)x;
}

// The tag and the payload in one word.
static inline void put_bool(Reg *d, int b) { d->w[0] = T_BOOL; d->w[1] = b != 0; }

static inline int get_bool(Reg *p) { return (uint8_t)p->w[1] != 0; }

// The op `_JIT_PC` as the VM does it (7.4), then on: the next op (null), where it says (a jump's
// target, a `try`'s handler), or machine code leaves (1). For ops without a stencil, and the slow
// path of most that have one.
#define VM_HELPER                                                                      \
    do {                                                                               \
        Fn *next = (Fn *)vm_op()(st, U(_JIT_PC));                                      \
        if (!next) {                                                                   \
            r = st->r;                                                                 \
            NEXT;                                                                      \
        }                                                                              \
        if ((uintptr_t)next == 1) return 0;                                            \
        [[clang::musttail]] return next(st->r, st);                                    \
    } while (0)
PN int64_t op_vm(Reg *r, St *st) { VM_HELPER; }

// Numbers, one a float (`st->num`), else the VM's code for the op (as `op_vm`).
#define NUM_HELPER                                                                     \
    do {                                                                               \
        uint64_t k = st->num(st, U(_JIT_PC));                                          \
        if (k == 1) {                                                                  \
            r = st->r;                                                                 \
            NEXT;                                                                      \
        }                                                                              \
        if (k == 2) {                                                                  \
            r = st->r;                                                                 \
            JUMP;                                                                      \
        }                                                                              \
        VM_HELPER;                                                                     \
    } while (0)
// The slow path of `%` and `**`.
PN int64_t op_num(Reg *r, St *st) { NUM_HELPER; }

// The slow path of `+ - * /` and the comparisons: two numbers, a float among them (or `/` of two
// ints), as `ops::binop` does them; anything else `NUM_HELPER`'s, as is a division by zero. Only
// these stencils use the float registers, for a register's payload alone (8 bytes: no stall). The
// left side is `_JIT_A`, the right `_JIT_B` or the immediate; `_JIT_N` has bit 0 when the left is a
// temporary, bit 1 when the right is. `x op= y` has its target as both `_JIT_A` and `_JIT_D`.
#define FL __attribute__((target("sse2")))
// A number as a float (0: not one; 1: a float; 2: an int). `EXACT`: an int over 2^53 is no number,
// for a comparison is of the values themselves (`ops::cmp_int_float`).
FL static inline int number(const Reg *p, int exact, double *x) {
    if (IS(p, T_FLOAT)) {
        __builtin_memcpy(x, &p->w[1], 8);
        return 1;
    }
    if (!IS(p, T_INT)) return 0;
    int64_t i = INT(p);
    if (exact && (uint64_t)(i + (1ll << 53)) > (1ull << 54)) return 0;
    *x = (double)i;
    return 2;
}
FL static inline void put_float(Reg *d, double x) {
    d->w[0] = T_FLOAT;
    __builtin_memcpy(&d->w[1], &x, 8);
}
#define FLOATS(name, RIGHT, EXACT, INTS, OK, DO) FLOATS_OR(name, RIGHT, EXACT, INTS, OK, DO, )
#define FLOATS_OR(name, RIGHT, EXACT, INTS, OK, DO, ELSE)                              \
    FL PN int64_t name(Reg *r, St *st) {                                               \
        double p, q;                                                                   \
        int a = number(REG(_JIT_A), EXACT, &p), b = RIGHT(EXACT);                      \
        if (a && b && ((a & b) != 2 || INTS) && (OK)) {                                \
            if (U(_JIT_N) & 1) EMPTY(REG(_JIT_A));          \
            if (U(_JIT_N) & 2) EMPTY(REG(_JIT_B));          \
            DO;                                                                        \
        }                                                                              \
        ELSE                                                                           \
        NUM_HELPER;                                                                    \
    }
// Two strings compared (`_JIT_N` as for numbers): whether it was done, `order` then under, at or over 0.
// By their bytes, eight at a time: an `Rc`'s allocation is whole words. A temporary is let go of, its
// string held elsewhere too: by one more where both sides are one string and temporaries.
static inline int texts(Reg *a, Reg *b, int64_t *order) {
    if (!IS(a, T_STR) || !IS(b, T_STR) || !a->w[1] || !b->w[1]) return 0;
    int64_t least = 2 + (U(_JIT_N) == 3 && a->w[1] == b->w[1]);
    if ((U(_JIT_N) & 1) && *(int64_t *)a->w[1] < least) return 0;
    if ((U(_JIT_N) & 2) && *(int64_t *)b->w[1] < least) return 0;
    const uint64_t *p = (const uint64_t *)(a->w[1] + RC_VALUE), *q = (const uint64_t *)(b->w[1] + RC_VALUE);
    uint64_t n = a->w[2], m = b->w[2], len = n < m ? n : m;
    *order = (n > m) - (n < m);
    for (uint64_t i = 0; p != q && i < len; i += 8) {
        uint64_t x = p[i / 8], y = q[i / 8];
        if (len - i < 8) {
            uint64_t mask = ~0ull >> (64 - 8 * (len - i));
            x &= mask;
            y &= mask;
        }
        if (x != y) {
            *order = __builtin_bswap64(x) < __builtin_bswap64(y) ? -1 : 1;
            break;
        }
    }
    if (U(_JIT_N) & 1) {
        *(int64_t *)a->w[1] -= 1;
        EMPTY(a);
    }
    if (U(_JIT_N) & 2) {
        *(int64_t *)b->w[1] -= 1;
        EMPTY(b);
    }
    return 1;
}
// The register `_JIT_D` once the temporaries are gone: one of them, or plain.
#define TD (PLAIN(REG(_JIT_D)) || ((U(_JIT_N) & 1) && HOLE(_JIT_D) == HOLE(_JIT_A)) || ((U(_JIT_N) & 2) && HOLE(_JIT_D) == HOLE(_JIT_B)))
#define TEXTS(OK, DO) { int64_t order; if ((OK) && texts(REG(_JIT_A), REG(_JIT_B), &order)) DO; }
#define FRR(exact) number(REG(_JIT_B), exact, &q)
#define FRI(exact) (q = (double)IMM, 2)
#define FD PLAIN(REG(_JIT_D))
#define FPUT(x) do { double z = (x); put_float(REG(_JIT_D), z); NEXT; } while (0)
#define FBOOL(x) do { int z = (x); put_bool(REG(_JIT_D), z); NEXT; } while (0)
#define FJUMP(x) do { if (x) NEXT; JUMP; } while (0)
#define FARITH(name, OP) FLOATS(name##_rr, FRR, 0, 0, FD, FPUT(p OP q)) FLOATS(name##_ri, FRI, 0, 0, FD, FPUT(p OP q))
FARITH(op_fadd, +)
// The string `y` put after `x`'s text, where it is (5.3; `Str::append`): `x` grew before and has room, nothing
// else holds it, not even the char cache (a weak count of its own), and `y` is short and ASCII. By whole
// words: `y`'s allocation is, and what is past `x`'s length is no one's.
static inline int append(Reg *x, const Reg *y) {
    if (!IS(x, T_STR) || x->w[1] || !IS(y, T_STR) || !y->w[1]) return 0;
    uint64_t *g = (uint64_t *)x->w[2], *len = (uint64_t *)((char *)g + HOLE(_JIT_GR_LEN)), n = y->w[2];
    if (g[0] != 1 || g[1] != 1 || n > 64 || *len + ((n + 7) & ~7ull) > *(uint64_t *)((char *)g + HOLE(_JIT_GR_CAP))) return 0;
    char *to = *(char **)((char *)g + HOLE(_JIT_GR_PTR)) + *len;
    const uint64_t *from = (const uint64_t *)(y->w[1] + RC_VALUE);
    for (uint64_t i = 0; i < n; i += 8) {
        uint64_t w = from[i / 8];
        if (n - i < 8) w &= ~0ull >> (64 - 8 * (n - i));
        if (w & 0x8080808080808080) return 0;
        __builtin_memcpy(to + i, &w, 8);
    }
    *len += n;
    *(uint64_t *)((char *)g + HOLE(_JIT_GR_CHARS)) += n;
    return 1;
}
// The slow path of `x += y`: numbers, a float among them, or strings. (`y` freed by Rust: a panic there is seen
// by the op's helper.)
#define APPEND                                                                         \
    if (append(REG(_JIT_A), REG(_JIT_B))) {                                            \
        Reg *y = REG(_JIT_B);                                                          \
        if (!(U(_JIT_N) & 2)) NEXT;                                                    \
        if (*(int64_t *)y->w[1] > 1) {                                                 \
            *(int64_t *)y->w[1] -= 1;                                                  \
            EMPTY(y);                                                                  \
            NEXT;                                                                      \
        }                                                                              \
        if (st->empty(st, U(_JIT_B) / sizeof(Reg), 1)) NEXT;                           \
    }
FLOATS_OR(op_append, FRR, 0, 0, FD, FPUT(p + q), APPEND)
FARITH(op_fsub, -)
FARITH(op_fmul, *)
FLOATS(op_fdiv_rr, FRR, 0, 1, FD && q != 0, FPUT(p / q))
FLOATS(op_fdiv_ri, FRI, 0, 1, FD && q != 0, FPUT(p / q))
#define FCMP(name, OP)                                                                 \
    FLOATS_OR(op_f##name##_rr, FRR, 1, 0, FD, FBOOL(p OP q), TEXTS(TD, FBOOL(order OP 0))) \
    FLOATS(op_f##name##_ri, FRI, 1, 0, FD, FBOOL(p OP q))                              \
    FLOATS_OR(op_fj##name##_rr, FRR, 1, 0, 1, FJUMP(p OP q), TEXTS(1, FJUMP(order OP 0))) \
    FLOATS(op_fj##name##_ri, FRI, 1, 0, 1, FJUMP(p OP q))
FCMP(lt, <)
FCMP(le, <=)
FCMP(gt, >)
FCMP(ge, >=)
FCMP(eq, ==)
FCMP(ne, !=)

// The VM from this op (`_JIT_PC`) on: it runs the rest of the run (`st->step` returns null), so
// the VM's loop stays as it is. A step that names machine code to go on with is followed.
#define STEP                                                                           \
    do {                                                                               \
        st->pc = U(_JIT_PC);                                                           \
        Fn *next = (Fn *)st->step(st);                                                 \
        if (!next) return 0;                                                           \
        [[clang::musttail]] return next(st->r, st);                                    \
    } while (0)
PN int64_t op_step(Reg *r, St *st) {
    (void)r;
    STEP;
}

// `Int`: an int literal that fits 32 bits (others take op_step).
PN int64_t op_int(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    if (!PLAIN(d)) SLOW;
    put_int(d, IMM);
    NEXT;
}

// `Move`, `Declare`: a temporary moved into a register holding nothing that needs a drop.
PN int64_t op_move(Reg *r, St *st) {
    Reg *d = REG(_JIT_D), *a = REG(_JIT_A);
    if (!PLAIN(d)) SLOW;
    uint64_t w0 = a->w[0], w1 = a->w[1], w2 = a->w[2];
    EMPTY(a);
    d->w[0] = w0;
    d->w[1] = w1;
    d->w[2] = w2;
    NEXT;
}

// `Get` of a plain value or one copied by its count (`rc_kind`): a local's copy (its count goes
// up), or a temporary's move (`_t`). `Dup` is the local's copy. `_first`: where a fused step's first op
// goes on when the step can't be done, its slow path in it.
#define GET(name, TEMP, ELSE)                                                          \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *d = REG(_JIT_D), *a = REG(_JIT_A);                                         \
        int rc = rc_kind(a);                                                            \
        if ((!PLAIN(a) && !rc) || IS(a, T_NONE) || !PLAIN(d)) ELSE;                \
        uint64_t w0 = a->w[0], w1 = a->w[1], w2 = a->w[2];                              \
        if (rc && !(TEMP)) count_up(w1, w2);                                            \
        FORGET(_JIT_A, TEMP);                                                           \
        d->w[0] = w0;                                                                   \
        d->w[1] = w1;                                                                   \
        d->w[2] = w2;                                                                   \
        NEXT;                                                                           \
    }
GET(op_get, 0, SLOW)
GET(op_get_t, 1, SLOW)
GET(op_get_first, 0, VM_HELPER)

// `Lit`: a constant (`_JIT_K`, its address in the code's constants), plain or copied by its count.
PN int64_t op_lit(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *k = konst();
    int rc = rc_kind(k);
    if (!PLAIN(d) || (!rc && !PLAIN(k))) SLOW;
    uint64_t w0 = k->w[0], w1 = k->w[1], w2 = k->w[2];
    if (rc) count_up(w1, w2);
    d->w[0] = w0;
    d->w[1] = w1;
    d->w[2] = w2;
    NEXT;
}

// Where a field name was last found (`Name::method`).
static inline const uint32_t *hint(void) {
    const uint32_t *h;
    __asm__("movabsq $_JIT_HINT, %0" : "=r"(h));
    return h;
}
// The value of the dict `d`'s entry for the field name `_JIT_K`, where that name was last found: null
// when it isn't there (its key another string, or removed), when `d` is no dict or when the
// dict is in use (`WRITE`: at all, else for writing).
static inline Reg *field(const Reg *d, int write) {
    if (!IS(d, T_DICT)) return 0;
    char *m = (char *)d->w[1];
    int64_t flag = *(int64_t *)(m + HOLE(_JIT_DI_FLAG));
    if (write ? flag != 0 : flag < 0) return 0;
    uint64_t i = *hint();
    if (i >= *(uint64_t *)(m + HOLE(_JIT_DI_LEN))) return 0;
    char *e = *(char **)(m + HOLE(_JIT_DI_PTR)) + i * U(_JIT_DI_SIZE);
    if (*(const void **)(e + HOLE(_JIT_DI_KEY)) != (const void *)konst()) return 0;
    Reg *v = (Reg *)(e + HOLE(_JIT_DI_VALUE));
    return IS(v, T_NONE) ? 0 : v;
}
// `k` holds a string that is held elsewhere too: letting it go is a count.
static inline int key(const Reg *k) { return IS(k, T_STR) && k->w[1] && *(int64_t *)k->w[1] > 1; }
// An index's register emptied: an int, or a `key`.
#define DROP_KEY(k) do { if (IS(k, T_STR)) *(int64_t *)(k)->w[1] -= 1; EMPTY(k); } while (0)
// The list `d`'s item at the int `k`, or the dict's at the string `k`; or null.
static inline Reg *item(St *st, const Reg *d, const Reg *k, int write) {
    if (IS(d, T_DICT) && key(k)) return st->find(st, d, k);
    if (!IS(d, T_LIST) || !IS(k, T_INT)) return 0;
    char *l = (char *)d->w[1];
    int64_t flag = *(int64_t *)(l + HOLE(_JIT_LI_FLAG));
    if (write ? flag != 0 : flag < 0) return 0;
    uint64_t n = *(uint64_t *)(l + HOLE(_JIT_LI_LEN));
    int64_t i = INT(k);
    if (i < 0) i += (int64_t)n;
    return (uint64_t)i < n ? *(Reg **)(l + HOLE(_JIT_LI_PTR)) + i : 0;
}
// `c` holds its list or dict's last count: letting it go is the VM's.
#define LAST(c) (*(int64_t *)(c)->w[1] == 1)
#define LET_GO(c) do { *(int64_t *)(c)->w[1] -= 1; EMPTY(c); } while (0)
// Whether letting go of `p` is one less on its count: another holds its value too, and it is no
// function, whose last holder but one the collector is told of (`closure_dropped`).
#define COUNTS(p) (rc_kind(p) && !IS(p, T_FUNC) && *count(p) > 1)
// The register `p` let go of; one that isn't that simple goes to Rust.
#define LET(p) do { if (!PLAIN(p)) { if (!COUNTS(p)) SLOW; *count(p) -= 1; } EMPTY(p); } while (0)
// `e`, plain or copied by its count, into `d`.
#define COPY(d, e) do {                                                                \
        uint64_t w0 = (e)->w[0], w1 = (e)->w[1], w2 = (e)->w[2];                        \
        if (rc_kind(e)) count_up(w1, w2);                                               \
        (d)->w[0] = w0;                                                                 \
        (d)->w[1] = w1;                                                                 \
        (d)->w[2] = w2;                                                                 \
    } while (0)

// The string `d`'s character at the int `k` as a string (`st->chars`), or null: `d` is all ASCII, as a
// short one is seen to be here and a long one is known to be (`st->ascii`).
static inline const Reg *letter(St *st, const Reg *d, int64_t i) {
    if (!IS(d, T_STR) || !d->w[1]) return 0;
    uint64_t at = d->w[1] + RC_VALUE, n = d->w[2];
    if (i < 0) i += (int64_t)n;
    if ((uint64_t)i >= n) return 0;
    if (n < 64) {
        const uint64_t *w = (const uint64_t *)at;
        uint64_t all = 0, last = (n - 1) / 8;
        for (uint64_t j = 0; j < last; j++) all |= w[j];
        all |= w[last] & (~0ull >> (8 * (8 * last + 8 - n)));
        if (all & 0x8080808080808080) return 0;
    } else if (at != st->ascii[0] && at != st->ascii[1]) {
        return 0;
    }
    return st->chars + ((const uint8_t *)at)[i];
}

// `Index`, a list by an int in range or a dict by a string it has: the item, plain or copied by its
// count, over the holder in `d`, whose count goes one down (its last one is the VM's to free); the
// index's register emptied. The same for a string's character.
PN int64_t op_index(Reg *r, St *st) {
    Reg *d = REG(_JIT_D), *k = REG(_JIT_B);
    const Reg *e = item(st, d, k, 0);
    if (!e && IS(k, T_INT)) e = letter(st, d, INT(k));
    if (!e || LAST(d) || (!rc_kind(e) && !PLAIN(e))) SLOW;
    uint64_t holder = d->w[1];
    COPY(d, e);
    *(int64_t *)holder -= 1;
    DROP_KEY(k);
    NEXT;
}

// `IterNext` of a list or a dict (the last loop's state, `_JIT_N` bytes; any other's `Items` are empty), its
// end the VM's: the item moved to its variable (`_JIT_A` on), a copy of one that needs a drop to the
// loop's own registers (`_JIT_B` on), where a dict's value goes that has no variable. All of them are
// free, or it is the VM's.
#define CAN_TAKE(v, d, keep) (PLAIN(d) && (PLAIN(v) || (rc_kind(v) && PLAIN(keep))))
#define TAKE(v, d, keep) do {                                                          \
        uint64_t w0 = (v)->w[0], w1 = (v)->w[1], w2 = (v)->w[2];                        \
        if (!PLAIN(v)) {                                                               \
            count_up(w1, w2);                                                          \
            (keep)->w[0] = w0;                                                          \
            (keep)->w[1] = w1;                                                          \
            (keep)->w[2] = w2;                                                          \
        }                                                                              \
        (d)->w[0] = w0;                                                                 \
        (d)->w[1] = w1;                                                                 \
        (d)->w[2] = w2;                                                                 \
    } while (0)
#define ITER_NEXT(name, TWO)                                                           \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Items *s = (Items *)(*st->iters + (*st->iters_len - 1) * U(_JIT_N));            \
        Reg *a = REG(_JIT_A), *keep = REG(_JIT_B), *v = s->at;                          \
        if (v == s->end) SLOW;                                                         \
        if (s->pairs) {                                                                \
            Reg *value = TWO ? a + 1 : keep + 2;                                        \
            if (!CAN_TAKE(v, a, keep) || !PLAIN(value)) SLOW;                           \
            if (TWO && !CAN_TAKE(v + 1, value, keep + 1)) SLOW;                         \
            TAKE(v, a, keep);                                                          \
            if (TWO) {                                                                 \
                TAKE(v + 1, value, keep + 1);                                          \
            } else {                                                                   \
                value->w[0] = v[1].w[0];                                               \
                value->w[1] = v[1].w[1];                                               \
                value->w[2] = v[1].w[2];                                               \
            }                                                                          \
            s->at = v + 2;                                                             \
            NEXT;                                                                      \
        }                                                                              \
        if (!CAN_TAKE(v, a + TWO, keep + TWO) || (TWO && !PLAIN(a))) SLOW;              \
        TAKE(v, a + TWO, keep + TWO);                                                  \
        if (TWO) put_int(a, s->i);                                                     \
        s->i += 1;                                                                     \
        s->at = v + 1;                                                                 \
        NEXT;                                                                          \
    }
ITER_NEXT(op_iter_next, 0)
ITER_NEXT(op_iter_next_two, 1)

// Steps of several ops (machine.rs `fused`), on from the last of them (`_JIT_JUMP`). `Get` of a local, its index
// (an int `_JIT_IMM`, or the local `_JIT_B` plus it), `Index`: the item, the list's count left alone, no index put in a
// register. `Get` of a local, `Member`: the field.
static inline const Reg *local_item(const Reg *a, int64_t i) {
    if (!IS(a, T_LIST)) return 0;
    const char *l = (const char *)a->w[1];
    if (*(const int64_t *)(l + HOLE(_JIT_LI_FLAG)) < 0) return 0;
    uint64_t n = *(const uint64_t *)(l + HOLE(_JIT_LI_LEN));
    if (i < 0) i += (int64_t)n;
    return (uint64_t)i < n ? *(const Reg *const *)(l + HOLE(_JIT_LI_PTR)) + i : 0;
}
// An index's sum: one that wraps around is no list's index, from its end neither.
#define PLUS(k, n) ((int64_t)((uint64_t)INT(k) + (uint64_t)(n)))
#define PUT_ITEM(d, e) do {                                                            \
        if (!(e) || !PLAIN(d)) SLOW;                                                    \
        uint64_t w0 = (e)->w[0], w1 = (e)->w[1], w2 = (e)->w[2];                        \
        if (!PLAIN(e)) {                                                               \
            if (!rc_kind(e)) SLOW;                                                      \
            count_up(w1, w2);                                                          \
        }                                                                              \
        (d)->w[0] = w0;                                                                 \
        (d)->w[1] = w1;                                                                 \
        (d)->w[2] = w2;                                                                 \
        JUMP;                                                                          \
    } while (0)
PN int64_t op_local_item_i(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *e = local_item(REG(_JIT_A), IMM);
    PUT_ITEM(d, e);
}
PN int64_t op_local_item(Reg *r, St *st) {
    Reg *d = REG(_JIT_D), *k = REG(_JIT_B);
    if (!IS(k, T_INT)) SLOW;
    int64_t i = PLUS(k, IMM);
    const Reg *a = REG(_JIT_A), *e = IS(a, T_STR) ? letter(st, a, i) : local_item(a, i);
    PUT_ITEM(d, e);
}
PN int64_t op_local_member(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *e = field(REG(_JIT_A), 0);
    PUT_ITEM(d, e);
}
// `xs[i][j]`: the second index the local `_JIT_N` plus `_JIT_IMM2`.
PN int64_t op_local_item_2(Reg *r, St *st) {
    Reg *d = REG(_JIT_D), *k = REG(_JIT_B), *k2 = REG(_JIT_N);
    if (!IS(k, T_INT) || !IS(k2, T_INT)) SLOW;
    const Reg *e = local_item(REG(_JIT_A), PLUS(k, IMM));
    if (!e) SLOW;
    e = local_item(e, PLUS(k2, IMM2));
    PUT_ITEM(d, e);
}
// `xs[i] = v` on a local's list, `i` as above, `v` a local (`_JIT_N`), a plain constant (`_JIT_K`) or an int
// (`_JIT_IMM2`), over an item whose drop is one less on its count at most.
#define LOCAL_SET(name, V, OK, W0, W1, W2)                                             \
    PN int64_t name(Reg *r, St *st) {                                                  \
        const Reg *a = REG(_JIT_A), *k = REG(_JIT_B), *v = V;                           \
        (void)v;                                                                        \
        if (!IS(k, T_INT) || !(OK)) SLOW;                                               \
        Reg *e = (Reg *)local_item(a, PLUS(k, IMM));                                    \
        if (!e || *(const int64_t *)(a->w[1] + HOLE(_JIT_LI_FLAG)) != 0) SLOW;          \
        if (!PLAIN(e)) {                                                                \
            if (!COUNTS(e)) SLOW;                                                       \
            *count(e) -= 1;                                                             \
        }                                                                               \
        uint64_t w0 = (W0), w1 = (W1), w2 = (W2);                                       \
        if (v && rc_kind(v)) count_up(w1, w2);                                          \
        e->w[0] = w0;                                                                   \
        e->w[1] = w1;                                                                   \
        e->w[2] = w2;                                                                   \
        JUMP;                                                                          \
    }
LOCAL_SET(op_local_set, REG(_JIT_N), !IS(v, T_NONE) && (PLAIN(v) || rc_kind(v)), v->w[0], v->w[1], v->w[2])
LOCAL_SET(op_local_set_k, konst(), PLAIN(v), v->w[0], v->w[1], v->w[2])
LOCAL_SET(op_local_set_i, 0, 1, T_INT, (uint64_t)IMM2, 0)

// `CallBuiltin` on what needs no Rust, the arguments in the registers after `_JIT_D`: `div` of two ints, `min`
// and `max` of two (which count what their list would, 5.1), `abs` of an int.
#define BUILTIN2(name, OK, X, MADE)                                                    \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *d = REG(_JIT_D), *a = d + 1, *b = d + 2;                                   \
        if (!IS(a, T_INT) || !IS(b, T_INT) || !PLAIN(d)) SLOW;                          \
        int64_t p = INT(a), q = INT(b);                                                 \
        if (!(OK)) SLOW;                                                                \
        int64_t x = (X);                                                                \
        if (MADE) *st->made += MADE;                                                    \
        EMPTY(a);                                                                       \
        EMPTY(b);                                                                       \
        put_int(d, x);                                                                  \
        NEXT;                                                                           \
    }
BUILTIN2(op_div, q != 0 && q != -1, p / q - (p % q != 0 && (p < 0) != (q < 0)), 0)
BUILTIN2(op_min, 1, p < q ? p : q, 3)
BUILTIN2(op_max, 1, p > q ? p : q, 3)
PN int64_t op_abs(Reg *r, St *st) {
    Reg *d = REG(_JIT_D), *a = d + 1;
    if (!IS(a, T_INT) || INT(a) == INT64_MIN || !PLAIN(d)) SLOW;
    int64_t x = INT(a);
    EMPTY(a);
    put_int(d, x < 0 ? -x : x);
    NEXT;
}
// `len(xs)` of a local's list: `Get` and the call as one.
PN int64_t op_local_len(Reg *r, St *st) {
    const Reg *a = REG(_JIT_A);
    Reg *d = REG(_JIT_B);
    if (!IS(a, T_LIST) || !PLAIN(d) || *(const int64_t *)(a->w[1] + HOLE(_JIT_LI_FLAG)) < 0) SLOW;
    put_int(d, *(const int64_t *)(a->w[1] + HOLE(_JIT_LI_LEN)));
    JUMP;
}

// `SetIndex`: a dict's new key, or as `Index` finds it, over an item that needs no drop: the list or dict, the index and
// the value in the registers from `d` on, all three moved out.
PN int64_t op_set_index(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    if (IS(d + 2, T_NONE)) SLOW;
    Reg *e;
    if (IS(d, T_DICT)) {
        if (LAST(d) || !key(d + 1)) SLOW;
        e = st->set_key(st, d);
        if ((uintptr_t)e == 1) {
            LET_GO(d);
            DROP_KEY(d + 1);
            NEXT;
        }
    } else {
        e = item(st, d, d + 1, 1);
    }
    if (!e || LAST(d) || !PLAIN(e)) SLOW;
    uint64_t w0 = d[2].w[0], w1 = d[2].w[1], w2 = d[2].w[2];
    e->w[0] = w0;
    e->w[1] = w1;
    e->w[2] = w2;
    LET_GO(d);
    DROP_KEY(d + 1);
    EMPTY(d + 2);
    NEXT;
}

// Whether a key of the dict `d` may have a dict method's name.
#define NAMED(d) (*(uint8_t *)((d)->w[1] + HOLE(_JIT_DI_NAMED)))
// `PrepMethod` on a list or a string whose method this name found last (`_JIT_A` and `_JIT_B`: their kinds
// in `Name::method`'s upper half), or on a dict without a key of a method's name (`_JIT_N`: this is
// one, and no argument runs code): nothing to do, `CallMethod` finds it again.
PN int64_t op_prep_method(Reg *r, St *st) {
    const Reg *d = REG(_JIT_D);
    uint64_t kind = *hint() >> 16;
    if (IS(d, T_LIST) && kind == U(_JIT_B)) NEXT;
    if (IS(d, T_STR) && kind == U(_JIT_A)) NEXT;
    if (U(_JIT_N) && IS(d, T_DICT) && !NAMED(d)) NEXT;
    SLOW;
}
// `CallMethod`, `xs.push(x)` (`_JIT_IMM`: what `Name::method` is then) with room in the list: two more
// values made (5.1), as the VM counts them; null over the list.
PN int64_t op_push(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    if (!IS(d, T_LIST) || *hint() != (uint32_t)IMM || LAST(d) || IS(d + 1, T_NONE)) SLOW;
    char *l = (char *)d->w[1];
    uint64_t *len = (uint64_t *)(l + HOLE(_JIT_LI_LEN)), n = *len;
    if (*(int64_t *)(l + HOLE(_JIT_LI_FLAG)) != 0 || n >= *(uint64_t *)(l + HOLE(_JIT_LI_CAP))) SLOW;
    Reg *e = *(Reg **)(l + HOLE(_JIT_LI_PTR)) + n;
    uint64_t w0 = d[1].w[0], w1 = d[1].w[1], w2 = d[1].w[2];
    e->w[0] = w0;
    e->w[1] = w1;
    e->w[2] = w2;
    *len = n + 1;
    *st->made += 2;
    *(int64_t *)l -= 1;
    d->w[0] = T_NULL;
    EMPTY(d + 1);
    NEXT;
}

// `CallMethod`, `d.get(k)` and `d.get(k, x)` (`_JIT_N` arguments; `_JIT_IMM` as for `op_push`) after such a
// `PrepMethod`: the value or the other one over the dict, the arguments let go of (held elsewhere too, by
// two others when both are one string).
PN int64_t op_dict_get(Reg *r, St *st) {
    Reg *d = REG(_JIT_D), *k = d + 1, *x = d + 2;
    int two = U(_JIT_N) == 2;
    if (!IS(d, T_DICT) || *hint() != (uint32_t)IMM || LAST(d) || NAMED(d) || !key(k)) SLOW;
    const Reg *e = st->find(st, d, k);
    uint64_t holder = d->w[1];
    if (e) {
        if (!rc_kind(e) && !PLAIN(e)) SLOW;
        if (two && !PLAIN(x) && (!rc_kind(x) || !x->w[1] || *(int64_t *)x->w[1] < 2 + (x->w[1] == k->w[1]))) SLOW;
        COPY(d, e);
        if (two && !PLAIN(x)) *(int64_t *)x->w[1] -= 1;
    } else if (two) {
        uint64_t w0 = x->w[0], w1 = x->w[1], w2 = x->w[2];
        d->w[0] = w0;
        d->w[1] = w1;
        d->w[2] = w2;
    } else {
        d->w[0] = T_NULL;
    }
    *(int64_t *)holder -= 1;
    DROP_KEY(k);
    if (two) EMPTY(x);
    NEXT;
}

// `Member`, a dict's field: its value over the dict in `d`.
PN int64_t op_member(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *e = field(d, 0);
    if (!e || LAST(d) || (!rc_kind(e) && !PLAIN(e))) SLOW;
    *(int64_t *)d->w[1] -= 1;
    COPY(d, e);
    NEXT;
}

// `SetMember`, over a value that needs no drop: the dict and the value in the registers from `d` on.
PN int64_t op_set_member(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    Reg *e = field(d, 1);
    if (!e || LAST(d) || !PLAIN(e) || IS(d + 1, T_NONE)) SLOW;
    uint64_t w0 = d[1].w[0], w1 = d[1].w[1], w2 = d[1].w[2];
    e->w[0] = w0;
    e->w[1] = w1;
    e->w[2] = w2;
    LET_GO(d);
    EMPTY(d + 1);
    NEXT;
}

// `MemberOld` and `IndexOld`: the value `op=` starts from, a number, into the register after the
// dict, or after the list and its index.
PN int64_t op_member_old(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *e = field(d, 0);
    if (!e || !PLAIN(e) || !PLAIN(d + 1)) SLOW;
    COPY(d + 1, e);
    NEXT;
}
PN int64_t op_index_old(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *e = item(st, d, d + 1, 0);
    if (!e || !PLAIN(e) || !PLAIN(d + 2)) SLOW;
    COPY(d + 2, e);
    NEXT;
}

// `CompoundMember` and `CompoundIndex` on numbers: `old op rhs` (`OLD` registers on: after the dict, or
// after the list and its index) over the number there now; `CompoundStore`'s have no holder before
// them (`OLD` 0). `INT_OP`: whether two ints overflow; `DIV`: a `/`, of two ints a float.
#define STORE_OP(name, WHERE, OLD, INT_OP, OP, DIV)                                    \
    FL PN int64_t name(Reg *r, St *st) {                                               \
        Reg *d = REG(_JIT_D), *a = d + (OLD), *b = a + 1;                               \
        Reg *e = WHERE;                                                                \
        double p, q;                                                                   \
        int64_t x;                                                                     \
        if (!e || ((OLD) && LAST(d)) || !PLAIN(e)) SLOW;                               \
        int ka = number(a, 0, &p), kb = number(b, 0, &q);                              \
        if (!ka || !kb) SLOW;                                                          \
        if ((ka & kb) == 2 && !(DIV)) {                                                \
            if (INT_OP) SLOW;                                                          \
            put_int(e, x);                                                             \
        } else {                                                                       \
            if ((DIV) && q == 0) SLOW;                                                 \
            put_float(e, p OP q);                                                      \
        }                                                                              \
        EMPTY(a);                                                                      \
        EMPTY(b);                                                                      \
        if ((OLD) == 2) DROP_KEY(d + 1);                                               \
        if (OLD) LET_GO(d);                                                            \
        NEXT;                                                                          \
    }
#define STORE_OPS(name, WHERE, OLD)                                                    \
    STORE_OP(name##_add, WHERE, OLD, __builtin_add_overflow(INT(a), INT(b), &x), +, 0) \
    STORE_OP(name##_sub, WHERE, OLD, __builtin_sub_overflow(INT(a), INT(b), &x), -, 0) \
    STORE_OP(name##_mul, WHERE, OLD, __builtin_mul_overflow(INT(a), INT(b), &x), *, 0) \
    STORE_OP(name##_div, WHERE, OLD, (x = 0), /, 1)
STORE_OPS(op_cmember, field(d, 1), 1)
STORE_OPS(op_cindex, item(st, d, d + 1, 1), 2)

// `Bin` and `BinI` on two ints or two floats (an immediate is either): a stencil per operator and per operand
// that is a temporary (`_ta`, `_tb`, `_tab`). B is `RR` (`_JIT_B`'s int, whether it is one, whether it is a float,
// and its float) or `RI` (the immediate).
FL static inline double as_float(const Reg *p) {
    double x;
    __builtin_memcpy(&x, &p->w[1], 8);
    return x;
}
#define BIN(name, B_INT, B_OK, B_FL, B_NUM, TA, TB, EXPR, PUT, FLOAT_PUT)              \
    FL PN int64_t name(Reg *r, St *st) {                                               \
        Reg *a = REG(_JIT_A), *d = REG(_JIT_D);                                         \
        if (!PLAIN(d)) SLOW;                                                            \
        if (IS(a, T_INT) && (B_OK)) {                                                   \
            int64_t p = INT(a), q = (B_INT), x;                                         \
            (void)x;                                                                    \
            EXPR;                                                                       \
            FORGET(_JIT_A, TA);                                                         \
            FORGET(_JIT_B, TB);                                                         \
            PUT;                                                                        \
            NEXT;                                                                       \
        }                                                                               \
        if (!IS(a, T_FLOAT) || !(B_FL)) SLOW;                                           \
        double p = as_float(a), q = (B_NUM);                                            \
        FORGET(_JIT_A, TA);                                                             \
        FORGET(_JIT_B, TB);                                                             \
        FLOAT_PUT;                                                                      \
        NEXT;                                                                           \
    }
#define RR INT(REG(_JIT_B)), IS(REG(_JIT_B), T_INT), IS(REG(_JIT_B), T_FLOAT), as_float(REG(_JIT_B))
#define RI IMM, 1, 1, (double)IMM
// (`RR` and `RI` reach these already split: BI, BO, BF, BN.)
#define BIN_RR(name, BI, BO, BF, BN, EXPR, PUT, FP)                                    \
    BIN(name, BI, BO, BF, BN, 0, 0, EXPR, PUT, FP) BIN(name##_ta, BI, BO, BF, BN, 1, 0, EXPR, PUT, FP) \
    BIN(name##_tb, BI, BO, BF, BN, 0, 1, EXPR, PUT, FP) BIN(name##_tab, BI, BO, BF, BN, 1, 1, EXPR, PUT, FP)
#define BIN_RI(name, BI, BO, BF, BN, EXPR, PUT, FP)                                    \
    BIN(name, BI, BO, BF, BN, 0, 0, EXPR, PUT, FP) BIN(name##_ta, BI, BO, BF, BN, 1, 0, EXPR, PUT, FP)
#define ARITH(name, BX, B, BUILTIN, OP) BX(name, B, if (BUILTIN(p, q, &x)) SLOW, put_int(d, x), put_float(d, p OP q))
#define CMP(name, BX, B, OP) BX(name, B, , put_bool(d, p OP q), put_bool(d, p OP q))
// Floored, as `ops::floor_rem_int`; by zero, the VM raises it. (Floats: the VM's.)
#define REM(name, BX, B) BX(name, B, if (q == 0) SLOW; x = (q == -1) ? 0 : p % q; if (x != 0 && ((x < 0) != (q < 0))) x += q, put_int(d, x), (void)p; (void)q)

ARITH(op_add_rr, BIN_RR, RR, __builtin_add_overflow, +)
ARITH(op_sub_rr, BIN_RR, RR, __builtin_sub_overflow, -)
ARITH(op_mul_rr, BIN_RR, RR, __builtin_mul_overflow, *)
CMP(op_lt_rr, BIN_RR, RR, <)
CMP(op_le_rr, BIN_RR, RR, <=)
CMP(op_gt_rr, BIN_RR, RR, >)
CMP(op_ge_rr, BIN_RR, RR, >=)
CMP(op_eq_rr, BIN_RR, RR, ==)
CMP(op_ne_rr, BIN_RR, RR, !=)
ARITH(op_add_ri, BIN_RI, RI, __builtin_add_overflow, +)
ARITH(op_sub_ri, BIN_RI, RI, __builtin_sub_overflow, -)
ARITH(op_mul_ri, BIN_RI, RI, __builtin_mul_overflow, *)
CMP(op_lt_ri, BIN_RI, RI, <)
CMP(op_le_ri, BIN_RI, RI, <=)
CMP(op_gt_ri, BIN_RI, RI, >)
CMP(op_ge_ri, BIN_RI, RI, >=)
CMP(op_eq_ri, BIN_RI, RI, ==)
CMP(op_ne_ri, BIN_RI, RI, !=)
#undef RR
#undef RI
#define RR INT(REG(_JIT_B)), IS(REG(_JIT_B), T_INT), 0, 0
#define RI IMM, 1, 0, 0
REM(op_rem_rr, BIN_RR, RR)
REM(op_rem_ri, BIN_RI, RI)
#undef RR
#undef RI
#define RR INT(REG(_JIT_B)), IS(REG(_JIT_B), T_INT), IS(REG(_JIT_B), T_FLOAT), as_float(REG(_JIT_B))
#define RI IMM, 1, 1, (double)IMM

// `JumpCmp` and `JumpCmpI` on the same: to `_JIT_JUMP` when the comparison is false.
#define JCMP(name, B_INT, B_OK, B_FL, B_NUM, TA, TB, OP)                               \
    FL PN int64_t name(Reg *r, St *st) {                                               \
        Reg *a = REG(_JIT_A);                                                           \
        int yes;                                                                        \
        if (IS(a, T_INT) && (B_OK)) {                                                   \
            yes = INT(a) OP (B_INT);                                                    \
        } else {                                                                        \
            if (!IS(a, T_FLOAT) || !(B_FL)) SLOW;                                       \
            yes = as_float(a) OP (B_NUM);                                               \
        }                                                                               \
        FORGET(_JIT_A, TA);                                                             \
        FORGET(_JIT_B, TB);                                                             \
        if (yes) NEXT;                                                                  \
        JUMP;                                                                           \
    }
#define JCMP_RR(name, BI, BO, BF, BN, OP)                                              \
    JCMP(name, BI, BO, BF, BN, 0, 0, OP) JCMP(name##_ta, BI, BO, BF, BN, 1, 0, OP)     \
    JCMP(name##_tb, BI, BO, BF, BN, 0, 1, OP) JCMP(name##_tab, BI, BO, BF, BN, 1, 1, OP)
#define JCMP_RI(name, BI, BO, BF, BN, OP) JCMP(name, BI, BO, BF, BN, 0, 0, OP) JCMP(name##_ta, BI, BO, BF, BN, 1, 0, OP)
// A macro's arguments split only after they expand: these pass `RR`/`RI` through once more.
#define JC(X, name, B, OP) X(name, B, OP)
JC(JCMP_RR, op_jlt_rr, RR, <)
JC(JCMP_RR, op_jle_rr, RR, <=)
JC(JCMP_RR, op_jgt_rr, RR, >)
JC(JCMP_RR, op_jge_rr, RR, >=)
JC(JCMP_RR, op_jeq_rr, RR, ==)
JC(JCMP_RR, op_jne_rr, RR, !=)
JC(JCMP_RI, op_jlt_ri, RI, <)
JC(JCMP_RI, op_jle_ri, RI, <=)
JC(JCMP_RI, op_jgt_ri, RI, >)
JC(JCMP_RI, op_jge_ri, RI, >=)
JC(JCMP_RI, op_jeq_ri, RI, ==)
JC(JCMP_RI, op_jne_ri, RI, !=)

PN int64_t op_jump(Reg *r, St *st) { JUMP; }

// `JumpIfNot` on a bool (moved out, as the VM takes it).
PN int64_t op_jump_if_not(Reg *r, St *st) {
    Reg *c = REG(_JIT_A);
    if (!IS(c, T_BOOL)) SLOW;
    int yes = get_bool(c);
    EMPTY(c);
    if (yes) NEXT;
    JUMP;
}

// `JumpNull`: to `_JIT_JUMP` when a local (`_t`: a temporary, let go of) is null, or when it isn't.
#define JNULL(name, TEMP, YES, NO)                                                     \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *c = REG(_JIT_A);                                                           \
        int null = IS(c, T_NULL);                                                   \
        if (TEMP) LET(c);                                                               \
        if (null) YES;                                                                  \
        NO;                                                                             \
    }
JNULL(op_jnull, 0, JUMP, NEXT)
JNULL(op_jnull_t, 1, JUMP, NEXT)
JNULL(op_jvalue, 0, NEXT, JUMP)
JNULL(op_jvalue_t, 1, NEXT, JUMP)

// `Neg` of an int (the smallest has no negation: the VM raises the overflow) or a float (its sign
// bit turned), and `Not` of a bool: the operand a local's or a temporary (`_t`).
#define NEG(name, TEMP)                                                                \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A), *d = REG(_JIT_D);                                         \
        int f = IS(a, T_FLOAT);                                                    \
        if ((!f && (!IS(a, T_INT) || INT(a) == INT64_MIN)) || !PLAIN(d)) SLOW;     \
        int64_t x = f ? INT(a) ^ INT64_MIN : -INT(a);                                   \
        FORGET(_JIT_A, TEMP);                                                           \
        d->w[0] = f ? T_FLOAT : T_INT;          \
        d->w[1] = (uint64_t)x;                                                          \
        NEXT;                                                                           \
    }
NEG(op_neg, 0)
NEG(op_neg_t, 1)
#define NOT(name, TEMP)                                                                \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A), *d = REG(_JIT_D);                                         \
        if (!IS(a, T_BOOL) || !PLAIN(d)) SLOW;                                     \
        int x = !get_bool(a);                                                           \
        FORGET(_JIT_A, TEMP);                                                           \
        put_bool(d, x);                                                                 \
        NEXT;                                                                           \
    }
NOT(op_not, 0)
NOT(op_not_t, 1)

// `LoopLt`: both bounds are ints (`RangeCheck` made sure).
PN int64_t op_loop_lt(Reg *r, St *st) {
    if (INT(REG(_JIT_A)) < INT(REG(_JIT_B))) NEXT;
    JUMP;
}

// `Inc`: a range's counter, below its end, so it can't overflow.
PN int64_t op_inc(Reg *r, St *st) {
    Reg *a = REG(_JIT_A);
    if (IS(a, T_INT)) INT(a) = (int64_t)((uint64_t)INT(a) + 1);
    NEXT;
}

// `DeclareInt`: the counter's value into the loop variable.
PN int64_t op_declare_int(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    if (!PLAIN(d)) SLOW;
    put_int(d, INT(REG(_JIT_A)));
    NEXT;
}

// `CompoundI` and `Compound` (`x op= y`) on two ints or two floats, in place; `_tb`: the right side a temporary.
#define COMPOUND(name, B_INT, B_OK, B_FL, B_NUM, TB, BUILTIN, OP)                      \
    FL PN int64_t name(Reg *r, St *st) {                                               \
        Reg *a = REG(_JIT_A);                                                           \
        if (IS(a, T_INT) && (B_OK)) {                                                   \
            int64_t x;                                                                  \
            if (BUILTIN(INT(a), (B_INT), &x)) SLOW;                                     \
            FORGET(_JIT_B, TB);                                                         \
            INT(a) = x;                                                                 \
            NEXT;                                                                       \
        }                                                                               \
        if (!IS(a, T_FLOAT) || !(B_FL)) SLOW;                                           \
        double x = as_float(a) OP (B_NUM);                                              \
        FORGET(_JIT_B, TB);                                                             \
        put_float(a, x);                                                                \
        NEXT;                                                                           \
    }
#define CO_RI(name, BI, BO, BF, BN, ...) COMPOUND(name, BI, BO, BF, BN, 0, __VA_ARGS__)
#define CO_RR(name, BI, BO, BF, BN, ...) COMPOUND(name, BI, BO, BF, BN, 0, __VA_ARGS__) COMPOUND(name##_tb, BI, BO, BF, BN, 1, __VA_ARGS__)
#define CO(X, name, B, ...) X(name, B, __VA_ARGS__)
CO(CO_RI, op_cadd_ri, RI, __builtin_add_overflow, +)
CO(CO_RI, op_csub_ri, RI, __builtin_sub_overflow, -)
CO(CO_RI, op_cmul_ri, RI, __builtin_mul_overflow, *)
CO(CO_RR, op_cadd_rr, RR, __builtin_add_overflow, +)
CO(CO_RR, op_csub_rr, RR, __builtin_sub_overflow, -)
CO(CO_RR, op_cmul_rr, RR, __builtin_mul_overflow, *)

// `Clear`.
PN int64_t op_clear(Reg *r, St *st) {
    Reg *a = REG(_JIT_A);
    LET(a);
    NEXT;
}

// `Enter`: a scope counted as a made frame (5.12: `env::made`).
PN int64_t op_enter(Reg *r, St *st) {
    *st->made += (uint64_t)HOLE(_JIT_N);
    NEXT;
}

// `Leave`: the scope's registers (`_JIT_A` is its first, `_JIT_N` how many) left as a frame is
// (`env::leave_registers`): a tick, then, unless the collector has work, its registers emptied in
// order; from one that is freed with it on they go to Rust, as does all of it when it has. (No slow path but
// for a panic there.)
PN int64_t op_leave(Reg *r, St *st) {
    uint64_t first = (uint64_t)HOLE(_JIT_A), n = (uint64_t)HOLE(_JIT_N);
    if (*st->made >= *st->gc_at) {
        if (!st->leave(st, first, n)) STEP;
        r = st->r;
        NEXT;
    }
    *st->ticks += 1;
    Reg *p = r + first;
    for (uint64_t i = 0; i < n; i++) {
        if (!PLAIN(p + i)) {
            if (!COUNTS(p + i)) {
                if (!st->empty(st, first + i, n - i)) STEP;
                r = st->r;
                NEXT;
            }
            *count(p + i) -= 1;
        }
        EMPTY(p + i);
    }
    NEXT;
}
// A small scope (`_JIT_D`: its first register) whose registers all can be emptied here; else the tick isn't
// counted yet, and `op_leave` begins again.
#define LEAVE(name, SIZE)                                                              \
    PN int64_t name(Reg *r, St *st) {                                                  \
        if (*st->made >= *st->gc_at) SLOW;                                              \
        Reg *p = REG(_JIT_D);                                                           \
        _Pragma("unroll") for (int i = 0; i < SIZE; i++) LET(p + i);                    \
        *st->ticks += 1;                                                               \
        NEXT;                                                                          \
    }
LEAVE(op_leave_1, 1)
LEAVE(op_leave_2, 2)
LEAVE(op_leave_3, 3)
LEAVE(op_leave_4, 4)

// Such a scope left at the end of a round of a range's loop, and the next round begun: the counter (`_JIT_B`, its
// end in the next register) up, the scope entered again, its first register, the loop variable, set, then on
// after all that (`_JIT_JUMP`). After the last round the ops that follow `Leave` find that themselves.
#define ROUND(name, SIZE)                                                              \
    PN int64_t name(Reg *r, St *st) {                                                  \
        if (*st->made >= *st->gc_at) SLOW;                                              \
        Reg *p = REG(_JIT_D), *c = REG(_JIT_B);                                         \
        _Pragma("unroll") for (int i = 0; i < SIZE; i++) LET(p + i);                    \
        *st->ticks += 1;                                                               \
        int64_t i = (int64_t)((uint64_t)INT(c) + 1);                                    \
        if (!IS(c, T_INT) || i >= INT(c + 1)) NEXT;                                     \
        INT(c) = i;                                                                     \
        *st->made += SIZE + 1;                                                          \
        put_int(p, i);                                                                  \
        JUMP;                                                                          \
    }
ROUND(op_round_1, 1)
ROUND(op_round_2, 2)
ROUND(op_round_3, 3)
ROUND(op_round_4, 4)

// `EnvGet` (`_JIT_A` hops, `_JIT_B` index, `_JIT_D` the register), `EnvSet` (`_JIT_D` the
// value's register) and `CompoundEnv*` (`_JIT_N` the operator and the kind of right side,
// `_JIT_IMM` the right side): a Rust helper does the VM's fast case, or nothing and the VM's step
// does the op.
// The slot `hops` frames up at `index`, its value: null when a frame is in use (`write`: at all, else
// for writing), or the slot is empty (no value's tag) or, to write it, a constant's.
static inline Reg *outer(St *st, uint64_t hops, uint64_t index, int write) {
    char *fr = *(char *const *)st->captured + RC_VALUE;
    for (uint64_t h = hops; h; h--) {
        char *p = *(char **)(fr + U(_JIT_FR_PARENT));
        if (!p) return 0;
        fr = p + RC_VALUE;
    }
    int64_t flag = *(int64_t *)(fr + U(_JIT_FR_FLAG));
    if ((write ? flag != 0 : flag < 0) || index >= *(uint64_t *)(fr + U(_JIT_FR_LEN))) return 0;
    char *slot = *(char **)(fr + U(_JIT_FR_PTR)) + index * U(_JIT_SLOT_SIZE);
    Reg *v = (Reg *)(slot + U(_JIT_SLOT_VALUE));
    if (IS(v, T_NONE) || (write && *(uint8_t *)(slot + U(_JIT_SLOT_CONST)))) return 0;
    return v;
}

PN int64_t op_env_get(Reg *r, St *st) {
    const Reg *v = outer(st, U(_JIT_A), U(_JIT_B), 0);
    Reg *d = r + U(_JIT_D);
    if (v && PLAIN(d) && (rc_kind(v) || PLAIN(v))) {
        COPY(d, v);
        NEXT;
    }
    if (!st->env_get(st, (uint64_t)HOLE(_JIT_A), (uint64_t)HOLE(_JIT_B), (uint64_t)HOLE(_JIT_D))) SLOW;
    r = st->r;
    NEXT;
}

PN int64_t op_env_set(Reg *r, St *st) {
    Reg *v = outer(st, U(_JIT_A), U(_JIT_B), 1), *s = r + U(_JIT_D);
    if (v && PLAIN(v) && !IS(s, T_NONE)) {
        uint64_t w0 = s->w[0], w1 = s->w[1], w2 = s->w[2];
        v->w[0] = w0;
        v->w[1] = w1;
        v->w[2] = w2;
        EMPTY(s);
        NEXT;
    }
    if (!st->env_set(st, (uint64_t)HOLE(_JIT_A), (uint64_t)HOLE(_JIT_B), (uint64_t)HOLE(_JIT_D))) SLOW;
    r = st->r;
    NEXT;
}

PN int64_t op_cenv(Reg *r, St *st) {
    uint64_t kind = U(_JIT_N) >> 8, op = U(_JIT_N) & 0xff, at = (uint32_t)IMM;
    Reg *v = outer(st, U(_JIT_A), U(_JIT_B), 1);
    if (v && IS(v, T_INT)) {
        int64_t q = IMM, x;
        if (kind) {
            const Reg *b = kind == 1 ? r + at : outer(st, at >> 16, at & 0xffff, 0);
            if (!b || !IS(b, T_INT)) goto helper;
            q = INT(b);
        }
        if (op == 0 ? __builtin_add_overflow(INT(v), q, &x) : op == 1 ? __builtin_sub_overflow(INT(v), q, &x) : __builtin_mul_overflow(INT(v), q, &x)) goto helper;
        INT(v) = x;
        NEXT;
    }
helper:
    if (!st->cenv(st, (uint64_t)HOLE(_JIT_A), (uint64_t)HOLE(_JIT_B), (uint64_t)HOLE(_JIT_N), (uint64_t)IMM)) SLOW;
    r = st->r;
    NEXT;
}

// `CompoundOld`: an outer number `op=` starts from, into `_JIT_D`.
PN int64_t op_compound_old(Reg *r, St *st) {
    const Reg *v = outer(st, U(_JIT_A), U(_JIT_B), 0);
    Reg *d = REG(_JIT_D);
    if (!v || !PLAIN(v) || !PLAIN(d)) SLOW;
    COPY(d, v);
    NEXT;
}
// `CompoundStore` on numbers (`old op rhs` in `_JIT_D` and after it), over the number there now.
STORE_OPS(op_cstore, outer(st, U(_JIT_A), U(_JIT_B), 1), 0)

// A call site's cache: 64 bits patched in (`_JIT_CACHE`, an absolute relocation).
static inline Cache *cache(void) {
    Cache *c;
    __asm__("movabsq $_JIT_CACHE, %0" : "=r"(c));
    return c;
}

// Where the op after this one starts: where a call's caller goes on.
static inline void *after(void) {
    void *p;
    __asm__("leaq _JIT_CONTINUE(%%rip), %0" : "=r"(p));
    return p;
}

// In a function's allocation (value.rs `Callable`): its kind, 0 for a V2 function, and that one's
// declaration (an `Rc`) and frame chain (an `Env`).
#define FN_KIND(f) (*(uint64_t *)((f)->w[1] + RC_VALUE))
#define FN_DECL(f) (*(uint64_t *)((f)->w[1] + RC_VALUE + 8))
#define FN_ENV(f) ((const void *)((f)->w[1] + RC_VALUE + 16))

// Whether register `f` holds a function made where the one the site's cache saw was, and the cache is
// good.
static inline int seen(St *st, Reg *f, Cache *c) {
    return IS(f, T_FUNC) && FN_DECL(f) == c->decl && FN_KIND(f) == 0 && c->epoch == *st->epoch;
}

// Whether the collector is told when the running closure's last holder but one goes
// (`closure_dropped`): a frame it sees is remembered.
static inline int told(St *st) {
    if (*st->gc_at == UINT64_MAX) return 0; // None is.
    for (char *p = *(char *const *)st->captured; p; p = *(char **)(p + RC_VALUE + U(_JIT_FR_PARENT)))
        if (*(uint8_t *)(p + RC_VALUE + U(_JIT_FR_KEPT))) return 1;
    return 0;
}

// `Ret` and `RetNull` (`_JIT_A` the register, 0xffff for null; `_JIT_B` 1 when it is a
// temporary; `_JIT_N` the function scope's registers). Above the run's floor, when the
// collector has no work, the activation ends as the VM's `Ret` ends it (`machine_return`: the scope's
// registers let go of in order, then the callee, then what the result goes over; Rust frees what
// goes with one), and the caller's machine code goes on (7.3). A result that is neither plain nor
// copied by its count is Rust's, and a local function, whose copy going the collector may be told of; so
// is a return at the floor, where the result goes to Rust and machine code returns.
PN int64_t op_ret(Reg *r, St *st) {
    uint64_t len = *st->frames_len, src = U(_JIT_A), n = U(_JIT_N);
    Reg *v = r + src;
    int null = src == 0xffff;
    if (len != st->floor && *st->made < *st->gc_at && (null || (PLAIN(v) ? !IS(v, T_NONE) : rc_kind(v) && (U(_JIT_B) || !IS(v, T_FUNC))))) {
        uint64_t w0 = T_NULL, w1 = 0, w2 = 0;
        if (!null) {
            // A local's too: its copy and its register's end are one move.
            w0 = v->w[0], w1 = v->w[1], w2 = v->w[2];
            EMPTY(v);
        }
        *st->ticks += 1;
        // (Loops over a hole's count aren't unrolled: the remainder's test would take the hole's
        // value as an address, relative to the code.)
#pragma clang loop unroll(disable)
        for (uint64_t i = 0; i < n; i++) {
            if (!PLAIN(r + i)) {
                if (!COUNTS(r + i)) {
                    if (!st->empty(st, i, n - i)) SLOW;
                    break;
                }
                *count(r + i) -= 1;
            }
            EMPTY(r + i);
        }
        Act *a = *st->frames + (len - 1);
        Reg *cr = *st->regs + a->base;
        Reg *cf = cr + a->f, *cd = cr + a->dst;
        int64_t *strong = (int64_t *)cf->w[1];
        int held = *strong > 2 || (*strong == 2 && !told(st));
        *st->frames_len = len - 1;
        *st->depth -= 1;
        *st->top = st->base;
        st->code = a->code;
        st->base = a->base;
        st->captured = a->captured;
        st->r = cr;
        if (held) *strong -= 1;
        else if (!st->empty(st, a->f, 1)) SLOW;
        if (cf != cd) {
            EMPTY(cf);
            if (!PLAIN(cd)) {
                if (COUNTS(cd)) *count(cd) -= 1;
                else if (!st->empty(st, a->dst, 1)) SLOW;
            }
        }
        cd->w[0] = w0;
        cd->w[1] = w1;
        cd->w[2] = w2;
        [[clang::musttail]] return ((Fn *)st->rets[len - 1])(cr, st);
    }
    Fn *next = (Fn *)st->ret(st, src);
    if (!next) SLOW;
    if ((uintptr_t)next == 1) return 0;
    [[clang::musttail]] return next(st->r, st);
}

// `RetFramed` (`_JIT_A` as `Ret`'s): Rust's, which leaves the frame too.
PN int64_t op_ret_framed(Reg *r, St *st) {
    Fn *next = (Fn *)st->ret(st, U(_JIT_A));
    if (!next) SLOW;
    if ((uintptr_t)next == 1) return 0;
    [[clang::musttail]] return next(st->r, st);
}

// `Prep` (`_JIT_A` the callee's register, `_JIT_N` the arguments): for the callee the cache saw,
// its window counted (`prep_op!`); else a Rust helper does the VM's case for a function or a
// handle.
PN int64_t op_prep(Reg *r, St *st) {
    Cache *c = cache();
    if (seen(st, r + U(_JIT_A), c)) {
        *st->made += c->made;
        NEXT;
    }
    if (!st->prep(st, U(_JIT_A), U(_JIT_N), c)) SLOW;
    r = st->r;
    NEXT;
}

// `PrepMethod` of a dict's function (`field_callee`): a copy of it after the dict.
PN int64_t op_prep_field(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    const Reg *e = field(d, 0);
    if (!e || !IS(e, T_FUNC)) SLOW;
    COPY(d + 1, e);
    NEXT;
}

// `CallField` (`_JIT_A` the function's register, `_JIT_N` as `st->prep` takes it): its window counted and on
// to its `Call`, or the VM's.
PN int64_t op_call_field(Reg *r, St *st) {
    Cache *c = cache();
    Reg *f = r + U(_JIT_A);
    if (IS(f, T_NONE)) SLOW;
    if (seen(st, f, c) && *st->depth < st->depth_limit) {
        *st->made += c->made;
        NEXT;
    }
    if (!st->prep(st, U(_JIT_A), U(_JIT_N), c)) SLOW;
    r = st->r;
    NEXT;
}

// `PrepEnv` (`_JIT_B` hops, `_JIT_D` index): the outer name read as `EnvGet` reads it (a copy:
// the function's count goes up), then `Prep`.
PN int64_t op_prep_env(Reg *r, St *st) {
    Cache *c = cache();
    Reg *d = r + U(_JIT_A);
    char *fr = *(char *const *)st->captured + RC_VALUE;
    for (uint64_t h = U(_JIT_B); h; h--) {
        char *p = *(char **)(fr + U(_JIT_FR_PARENT));
        if (!p) goto helper;
        fr = p + RC_VALUE;
    }
    if (*(int64_t *)(fr + U(_JIT_FR_FLAG)) < 0 || U(_JIT_D) >= *(uint64_t *)(fr + U(_JIT_FR_LEN))) goto helper;
    char *slot = *(char **)(fr + U(_JIT_FR_PTR)) + U(_JIT_D) * U(_JIT_SLOT_SIZE);
    Reg *v = (Reg *)(slot + U(_JIT_SLOT_VALUE));
    if (!seen(st, v, c) || !PLAIN(d)) goto helper;
    *(uint64_t *)v->w[1] += 1;
    d->w[0] = v->w[0];
    d->w[1] = v->w[1];
    d->w[2] = v->w[2];
    *st->made += c->made;
    NEXT;
helper:
    if (!st->prep_env(st, U(_JIT_A), U(_JIT_B), U(_JIT_D), U(_JIT_N), c)) SLOW;
    r = st->r;
    NEXT;
}

// `Call` (`_JIT_D` the result's register, `_JIT_A` the callee's, `_JIT_N` the arguments, `_JIT_IMM`
// the site). The callee the cache saw, the depth within 5.9's limits, room for its window and its
// activation: the arguments moved into its window, its activation pushed (returning to the op after
// this one), and on in its machine code, as the VM's `Call` goes on in its loop. Anything else is a
// Rust helper's (the cache filled for a compiled callee with machine code; 1: machine code leaves),
// or, when it is too deep, the VM's.
PN int64_t op_call(Reg *r, St *st) {
    Cache *c = cache();
    Reg *fv = r + U(_JIT_A);
    uint64_t depth = *st->depth, top = *st->top, len = *st->frames_len;
    if (seen(st, fv, c) && depth < st->depth_limit && top + c->nregs <= *st->regs_len && len < *st->frames_cap) {
        Reg *w = *st->regs + top;
#pragma clang loop unroll(disable)
        for (uint64_t i = 0; i < U(_JIT_N); i++) {
            w[i] = fv[1 + i];
            EMPTY(fv + 1 + i);
        }
        Act *a = *st->frames + len;
        a->code = st->code;
        a->base = st->base;
        a->captured = st->captured;
        a->pc = (uint32_t)U(_JIT_PC) + 1;
        a->calls_at = (uint32_t)st->calls_at;
        a->site = (uint32_t)IMM;
        a->f = (uint16_t)U(_JIT_A);
        a->dst = (uint16_t)U(_JIT_D);
        *st->frames_len = len + 1;
        st->rets[len] = after();
        *st->depth = depth + 1;
        *st->top = top + c->nregs;
        *c->runs += 1;
        st->code = c->code;
        st->base = top;
        st->captured = FN_ENV(fv);
        st->r = w;
        [[clang::musttail]] return ((Fn *)c->entry)(w, st);
    }
    Fn *next = (Fn *)st->call(st, U(_JIT_D) | U(_JIT_A) << 16 | U(_JIT_N) << 32, (uint32_t)IMM | U(_JIT_PC) << 32, c, after());
    if (!next) SLOW;
    if ((uintptr_t)next == 1) return 0;
    [[clang::musttail]] return next(st->r, st);
}

// `StopIfInterrupted`: on, unless an interrupt came (the VM's step then ends the run, 6.5).
PN int64_t op_stop_if_interrupted(Reg *r, St *st) {
    if (__atomic_load_n(st->interrupted, __ATOMIC_SEQ_CST)) SLOW;
    NEXT;
}

// `RangeCheck`: a range's bounds are ints (else the VM raises its TypeError).
PN int64_t op_range_check(Reg *r, St *st) {
    if (!IS(REG(_JIT_A), T_INT) || !IS(REG(_JIT_B), T_INT)) SLOW;
    NEXT;
}

// The way in from Rust: `start` is the first op's machine code.
int64_t jit_enter(St *st, Fn *start) { return start(st->r, st); }
