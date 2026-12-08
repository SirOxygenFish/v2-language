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
#include <stdint.h>

// A register: an Option<Value>, 24 bytes. Its tag is a byte at offset 0; an int's or a float's
// payload is at offset 8, a bool's at offset 1. jit/mod.rs checks that layout at start and patches
// the tag values in (`_JIT_T_*`), or makes no machine code.
typedef struct { uint64_t w[3]; } Reg;

typedef struct St St;
#define PN __attribute__((preserve_none))
typedef PN int64_t Fn(Reg *r, St *st);

// The state machine code shares with jit/mod.rs (`St`, repr(C)): the window's first register, the
// op a step runs, and the Rust helpers. Rust keeps `r` current after every helper.
struct St {
    Reg *r;
    uint64_t pc;
    void *(*step)(St *);
    // The collector's counters (5.1): made values, scope exits, whether it has begun.
    uint64_t *made;
    uint32_t *ticks;
    const uint8_t *gc_active;
    // `Leave` once the collector has begun (all of `leave_registers`), and registers emptied
    // from one that needs a drop on (`empty_registers`). Zero only after a panic.
    uint64_t (*leave)(St *, uint64_t, uint64_t);
    uint64_t (*empty)(St *, uint64_t, uint64_t);
    // An outer name's op (5.12), the VM's fast case: done (non-zero) or nothing changed.
    uint64_t (*env_get)(St *, uint64_t, uint64_t, uint64_t);
    uint64_t (*env_set)(St *, uint64_t, uint64_t, uint64_t);
    uint64_t (*cenv)(St *, uint64_t, uint64_t, uint64_t, uint64_t);
    // `Ret` and `RetNull` (register 0xffff): the run's result set, or nothing.
    uint64_t (*ret)(St *, uint64_t);
};

// Operand holes: their "addresses" are the values patched in. Weak, so the compiler can't take
// them for non-zero (an address of a defined object is never null): a flag or offset may be 0.
#define HOLE_DECL extern char __attribute__((weak))
HOLE_DECL _JIT_A[], _JIT_B[], _JIT_D[], _JIT_IMM[], _JIT_PC[], _JIT_N[];
// The layout's tags: none's, int's, bool's; the plain kinds (null, bool, int, float) are the
// tags PLO..PLO+PSPAN.
HOLE_DECL _JIT_T_NONE[], _JIT_T_BOOL[], _JIT_T_INT[], _JIT_T_PLO[], _JIT_T_PSPAN[];
// Code holes: the next op, a jump's target, this op's slow path (op_step's copy for it).
extern Fn _JIT_CONTINUE, _JIT_JUMP, _JIT_SLOW;

#define HOLE(h) ((intptr_t)(h))
// An immediate: 32 bits, signed (jit/mod.rs patches a negative one as its two's complement).
#define IMM ((int64_t)(int32_t)HOLE(_JIT_IMM))
#define REG(h) ((Reg *)((char *)r + HOLE(h)))
#define TAG(p) (*(uint8_t *)(p))
#define INT(p) (*(int64_t *)((char *)(p) + 8))
#define IS(p, t) (TAG(p) == (uint8_t)HOLE(t))
// A value that needs no drop: none, null, a bool, an int, a float.
#define PLAIN(p) ((uint8_t)(TAG(p) - (uint8_t)HOLE(_JIT_T_PLO)) <= (uint8_t)HOLE(_JIT_T_PSPAN) || IS(p, _JIT_T_NONE))
#define NEXT [[clang::musttail]] return _JIT_CONTINUE(r, st)
#define JUMP [[clang::musttail]] return _JIT_JUMP(r, st)
#define SLOW [[clang::musttail]] return _JIT_SLOW(r, st)
// A temporary operand is moved out when read (5.12): its register emptied. Whether an operand is
// a temporary is known when the machine code is made: a stencil for each case (`_t` names).
#define FORGET(h, temp) do { if (temp) TAG(REG(h)) = (uint8_t)HOLE(_JIT_T_NONE); } while (0)

static inline void put_int(Reg *d, int64_t x) {
    d->w[0] = (uint8_t)HOLE(_JIT_T_INT);
    d->w[1] = (uint64_t)x;
}

// The tag and the payload in one word.
static inline void put_bool(Reg *d, int b) { d->w[0] = (uint8_t)HOLE(_JIT_T_BOOL) | ((uint64_t)(b != 0) << 8); }

static inline int get_bool(Reg *p) { return *((uint8_t *)p + 1) != 0; }

// The VM from this op (`_JIT_PC`) on: it runs the rest of the run (`st->step` returns null), so
// the VM's loop stays as it is. A step that names machine code to go on with is followed.
PN int64_t op_step(Reg *r, St *st) {
    (void)r;
    st->pc = (uint64_t)HOLE(_JIT_PC);
    Fn *next = (Fn *)st->step(st);
    if (!next) return 0;
    [[clang::musttail]] return next(st->r, st);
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
    TAG(a) = (uint8_t)HOLE(_JIT_T_NONE);
    d->w[0] = w0;
    d->w[1] = w1;
    d->w[2] = w2;
    NEXT;
}

// `Get` of a plain value: a local's copy, or a temporary's move (`_t`).
#define GET(name, TEMP)                                                                \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *d = REG(_JIT_D), *a = REG(_JIT_A);                                         \
        if (!PLAIN(a) || IS(a, _JIT_T_NONE) || !PLAIN(d)) SLOW;                         \
        uint64_t w0 = a->w[0], w1 = a->w[1], w2 = a->w[2];                              \
        FORGET(_JIT_A, TEMP);                                                           \
        d->w[0] = w0;                                                                   \
        d->w[1] = w1;                                                                   \
        d->w[2] = w2;                                                                   \
        NEXT;                                                                           \
    }
GET(op_get, 0)
GET(op_get_t, 1)

// `Bin` and `BinI` on two ints: a stencil per operator and per operand that is a temporary
// (`_ta`, `_tb`, `_tab`). B is `RR` (`_JIT_B`'s int, and whether it is one) or `RI` (the immediate).
#define BIN(name, B_INT, B_OK, TA, TB, EXPR, PUT)                                      \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A), *d = REG(_JIT_D);                                         \
        if (!IS(a, _JIT_T_INT) || !(B_OK) || !PLAIN(d)) SLOW;                           \
        int64_t p = INT(a), q = (B_INT), x;                                             \
        (void)x;                                                                        \
        EXPR;                                                                           \
        FORGET(_JIT_A, TA);                                                             \
        FORGET(_JIT_B, TB);                                                             \
        PUT;                                                                            \
        NEXT;                                                                           \
    }
#define RR INT(REG(_JIT_B)), IS(REG(_JIT_B), _JIT_T_INT)
#define RI IMM, 1
// (`RR` and `RI` reach these already split in two: BI, BO.)
#define BIN_RR(name, BI, BO, EXPR, PUT)                                                \
    BIN(name, BI, BO, 0, 0, EXPR, PUT) BIN(name##_ta, BI, BO, 1, 0, EXPR, PUT)         \
    BIN(name##_tb, BI, BO, 0, 1, EXPR, PUT) BIN(name##_tab, BI, BO, 1, 1, EXPR, PUT)
#define BIN_RI(name, BI, BO, EXPR, PUT) BIN(name, BI, BO, 0, 0, EXPR, PUT) BIN(name##_ta, BI, BO, 1, 0, EXPR, PUT)
#define ARITH(name, BX, B, BUILTIN) BX(name, B, if (BUILTIN(p, q, &x)) SLOW, put_int(d, x))
#define CMP(name, BX, B, OP) BX(name, B, , put_bool(d, p OP q))
// Floored, as `ops::floor_rem_int`; by zero, the VM raises it.
#define REM(name, BX, B) BX(name, B, if (q == 0) SLOW; x = (q == -1) ? 0 : p % q; if (x != 0 && ((x < 0) != (q < 0))) x += q, put_int(d, x))

ARITH(op_add_rr, BIN_RR, RR, __builtin_add_overflow)
ARITH(op_sub_rr, BIN_RR, RR, __builtin_sub_overflow)
ARITH(op_mul_rr, BIN_RR, RR, __builtin_mul_overflow)
REM(op_rem_rr, BIN_RR, RR)
CMP(op_lt_rr, BIN_RR, RR, <)
CMP(op_le_rr, BIN_RR, RR, <=)
CMP(op_gt_rr, BIN_RR, RR, >)
CMP(op_ge_rr, BIN_RR, RR, >=)
CMP(op_eq_rr, BIN_RR, RR, ==)
CMP(op_ne_rr, BIN_RR, RR, !=)
ARITH(op_add_ri, BIN_RI, RI, __builtin_add_overflow)
ARITH(op_sub_ri, BIN_RI, RI, __builtin_sub_overflow)
ARITH(op_mul_ri, BIN_RI, RI, __builtin_mul_overflow)
REM(op_rem_ri, BIN_RI, RI)
CMP(op_lt_ri, BIN_RI, RI, <)
CMP(op_le_ri, BIN_RI, RI, <=)
CMP(op_gt_ri, BIN_RI, RI, >)
CMP(op_ge_ri, BIN_RI, RI, >=)
CMP(op_eq_ri, BIN_RI, RI, ==)
CMP(op_ne_ri, BIN_RI, RI, !=)

// `JumpCmp` and `JumpCmpI` on two ints: to `_JIT_JUMP` when the comparison is false.
#define JCMP(name, B_INT, B_OK, TA, TB, OP)                                            \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A);                                                           \
        if (!IS(a, _JIT_T_INT) || !(B_OK)) SLOW;                                        \
        int64_t p = INT(a), q = (B_INT);                                                \
        FORGET(_JIT_A, TA);                                                             \
        FORGET(_JIT_B, TB);                                                             \
        if (p OP q) NEXT;                                                               \
        JUMP;                                                                           \
    }
#define JCMP_RR(name, BI, BO, OP)                                                      \
    JCMP(name, BI, BO, 0, 0, OP) JCMP(name##_ta, BI, BO, 1, 0, OP)                     \
    JCMP(name##_tb, BI, BO, 0, 1, OP) JCMP(name##_tab, BI, BO, 1, 1, OP)
#define JCMP_RI(name, BI, BO, OP) JCMP(name, BI, BO, 0, 0, OP) JCMP(name##_ta, BI, BO, 1, 0, OP)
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
    if (!IS(c, _JIT_T_BOOL)) SLOW;
    int yes = get_bool(c);
    TAG(c) = (uint8_t)HOLE(_JIT_T_NONE);
    if (yes) NEXT;
    JUMP;
}

// `Neg` of an int (the smallest has no negation: the VM raises the overflow) and `Not` of a bool:
// the operand a local's or a temporary (`_t`).
#define NEG(name, TEMP)                                                                \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A), *d = REG(_JIT_D);                                         \
        if (!IS(a, _JIT_T_INT) || INT(a) == INT64_MIN || !PLAIN(d)) SLOW;               \
        int64_t x = -INT(a);                                                            \
        FORGET(_JIT_A, TEMP);                                                           \
        put_int(d, x);                                                                  \
        NEXT;                                                                           \
    }
NEG(op_neg, 0)
NEG(op_neg_t, 1)
#define NOT(name, TEMP)                                                                \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A), *d = REG(_JIT_D);                                         \
        if (!IS(a, _JIT_T_BOOL) || !PLAIN(d)) SLOW;                                     \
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
    if (IS(a, _JIT_T_INT)) INT(a) = (int64_t)((uint64_t)INT(a) + 1);
    NEXT;
}

// `DeclareInt`: the counter's value into the loop variable.
PN int64_t op_declare_int(Reg *r, St *st) {
    Reg *d = REG(_JIT_D);
    if (!PLAIN(d)) SLOW;
    put_int(d, INT(REG(_JIT_A)));
    NEXT;
}

// `CompoundI` and `Compound` (`x op= y`) on ints, in place; `_tb`: the right side a temporary.
#define COMPOUND(name, B_INT, B_OK, TB, BUILTIN)                                       \
    PN int64_t name(Reg *r, St *st) {                                                  \
        Reg *a = REG(_JIT_A);                                                           \
        if (!IS(a, _JIT_T_INT) || !(B_OK)) SLOW;                                        \
        int64_t x;                                                                      \
        if (BUILTIN(INT(a), (B_INT), &x)) SLOW;                                         \
        FORGET(_JIT_B, TB);                                                             \
        INT(a) = x;                                                                     \
        NEXT;                                                                           \
    }
#define CO_RI(name, BI, BO, BUILTIN) COMPOUND(name, BI, BO, 0, BUILTIN)
#define CO_RR(name, BI, BO, BUILTIN) COMPOUND(name, BI, BO, 0, BUILTIN) COMPOUND(name##_tb, BI, BO, 1, BUILTIN)
JC(CO_RI, op_cadd_ri, RI, __builtin_add_overflow)
JC(CO_RI, op_csub_ri, RI, __builtin_sub_overflow)
JC(CO_RI, op_cmul_ri, RI, __builtin_mul_overflow)
JC(CO_RR, op_cadd_rr, RR, __builtin_add_overflow)
JC(CO_RR, op_csub_rr, RR, __builtin_sub_overflow)
JC(CO_RR, op_cmul_rr, RR, __builtin_mul_overflow)

// `Clear` of a plain value.
PN int64_t op_clear(Reg *r, St *st) {
    Reg *a = REG(_JIT_A);
    if (!PLAIN(a)) SLOW;
    TAG(a) = (uint8_t)HOLE(_JIT_T_NONE);
    NEXT;
}

// `Enter`: a scope counted as a made frame (5.12: `env::made`).
PN int64_t op_enter(Reg *r, St *st) {
    *st->made += (uint64_t)HOLE(_JIT_N);
    NEXT;
}

// `Leave`: the scope's registers (`_JIT_A` is its first, `_JIT_N` how many) left as a frame is
// (`env::leave_registers`): a tick, then, before the collector has begun, its registers emptied in
// order; one that needs a drop and the rest go to Rust, as does all of it once it has begun.
PN int64_t op_leave(Reg *r, St *st) {
    uint64_t first = (uint64_t)HOLE(_JIT_A), n = (uint64_t)HOLE(_JIT_N);
    if (*st->gc_active) {
        if (!st->leave(st, first, n)) SLOW;
        r = st->r;
        NEXT;
    }
    *st->ticks += 1;
    Reg *p = r + first;
    for (uint64_t i = 0; i < n; i++) {
        if (!PLAIN(p + i)) {
            if (!st->empty(st, first + i, n - i)) SLOW;
            r = st->r;
            NEXT;
        }
        TAG(p + i) = (uint8_t)HOLE(_JIT_T_NONE);
    }
    NEXT;
}

// `EnvGet` (`_JIT_A` hops, `_JIT_B` index, `_JIT_D` the register), `EnvSet` (`_JIT_D` the
// value's register) and `CompoundEnv*` (`_JIT_N` the operator and the kind of right side,
// `_JIT_IMM` the right side): a Rust helper does the VM's fast case, or nothing and the VM's step
// does the op.
PN int64_t op_env_get(Reg *r, St *st) {
    if (!st->env_get(st, (uint64_t)HOLE(_JIT_A), (uint64_t)HOLE(_JIT_B), (uint64_t)HOLE(_JIT_D))) SLOW;
    r = st->r;
    NEXT;
}

PN int64_t op_env_set(Reg *r, St *st) {
    if (!st->env_set(st, (uint64_t)HOLE(_JIT_A), (uint64_t)HOLE(_JIT_B), (uint64_t)HOLE(_JIT_D))) SLOW;
    r = st->r;
    NEXT;
}

PN int64_t op_cenv(Reg *r, St *st) {
    if (!st->cenv(st, (uint64_t)HOLE(_JIT_A), (uint64_t)HOLE(_JIT_B), (uint64_t)HOLE(_JIT_N), (uint64_t)IMM)) SLOW;
    r = st->r;
    NEXT;
}

// `Ret` and `RetNull` (`_JIT_A` the register, 0xffff for null): the result goes to Rust, and
// machine code returns.
PN int64_t op_ret(Reg *r, St *st) {
    if (!st->ret(st, (uint64_t)HOLE(_JIT_A))) SLOW;
    (void)r;
    return 0;
}

// `RangeCheck`: a range's bounds are ints (else the VM raises its TypeError).
PN int64_t op_range_check(Reg *r, St *st) {
    if (!IS(REG(_JIT_A), _JIT_T_INT) || !IS(REG(_JIT_B), _JIT_T_INT)) SLOW;
    NEXT;
}

// The way in from Rust: `start` is the first op's machine code.
int64_t jit_enter(St *st, Fn *start) { return start(st->r, st); }
