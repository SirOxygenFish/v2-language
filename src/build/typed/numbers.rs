//! The C typed code is made of (INTERNALS 23.2): its types, and arithmetic and comparisons on
//! ints, floats, bools and null as `ops.rs` computes them, with a bail where `ops::binop` would
//! fail.

use crate::syntax::ast::BinOp;

/// What a name or an expression holds in typed code. `Bot`: a call's result whose callee's
/// return isn't known yet (the types are found to a fixed point); `Other`: a value typed code
/// doesn't take; `Conflict`: two of these on two paths.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Ty {
    #[default]
    Bot,
    Int,
    Float,
    Bool,
    Null,
    Other,
    Conflict,
}

pub(crate) fn join(a: Ty, b: Ty) -> Ty {
    match (a, b) {
        _ if a == b => a,
        (Ty::Bot, x) | (x, Ty::Bot) => x,
        _ => Ty::Conflict,
    }
}

fn number(t: Ty) -> bool {
    matches!(t, Ty::Int | Ty::Float)
}

/// Why there is no typed code: `Never` for this code, whatever its types; `Types` for these
/// types (an op they would make fail every time, a value typed code doesn't take).
#[derive(Debug, PartialEq)]
pub(crate) enum Refuse {
    Never,
    Types,
}

/// The result of `a op b` on these types, or why not. `Bot` in, `Bot` out.
pub(crate) fn bin_ty(op: BinOp, a: Ty, b: Ty) -> Result<Ty, Refuse> {
    if a == Ty::Bot || b == Ty::Bot {
        return Ok(Ty::Bot);
    }
    let plain = |t: Ty| matches!(t, Ty::Int | Ty::Float | Ty::Bool | Ty::Null);
    if !plain(a) || !plain(b) {
        return Err(Refuse::Types);
    }
    Ok(match op {
        BinOp::Eq | BinOp::Ne => Ty::Bool,
        BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge if number(a) && number(b) => Ty::Bool,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem | BinOp::Pow if a == Ty::Int && b == Ty::Int => Ty::Int,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem | BinOp::Pow | BinOp::Div if number(a) && number(b) => Ty::Float,
        _ => return Err(Refuse::Types),
    })
}

/// The C `bin_c` and the code around it use: numbers as `ops.rs` computes them, the stack
/// pointer, a float's bits.
pub(crate) const NUMBERS: &str = r#"/* The stack pointer, for the stack guard's line (no frame pointer needed). */
static inline uintptr_t SP(void) {
    uintptr_t sp;
#if defined(__x86_64__)
    __asm__ volatile("mov %%rsp, %0" : "=r"(sp));
#elif defined(__aarch64__)
    __asm__ volatile("mov %0, sp" : "=r"(sp));
#else
    sp = (uintptr_t)__builtin_frame_address(0);
#endif
    return sp;
}
static inline uint64_t BF(double x) { uint64_t u; memcpy(&u, &x, 8); return u; }
static inline double FB(uint64_t u) { double x; memcpy(&x, &u, 8); return x; }
/* ops.rs floor_rem_int and floor_rem_float. */
static inline int64_t vn_irem(int64_t a, int64_t b) {
    if (b == -1) return 0;
    int64_t r = a % b;
    if (r != 0 && ((r < 0) != (b < 0))) r += b;
    return r;
}
static inline double vn_frem(double a, double b) {
    double r = fmod(a, b);
    if (r == 0.0) return copysign(0.0, b);
    if ((r < 0.0) != (b < 0.0)) return r + b;
    return r;
}
/* ops.rs cmp_int_float: -1, 0, 1; 2 for NaN. */
static inline int vn_cmp_if(int64_t i, double f) {
    if (f != f) return 2;
    if (f >= 9223372036854775808.0) return -1;
    if (f < -9223372036854775808.0) return 1;
    double t = trunc(f);
    int64_t ti = (int64_t)t;
    if (i != ti) return i < ti ? -1 : 1;
    double frac = f - t;
    return frac > 0.0 ? -1 : frac < 0.0 ? 1 : 0;
}
/* ops.rs int_float_eq. */
static inline int vn_eq_if(int64_t i, double f) {
    return f - trunc(f) == 0.0 && f >= -9223372036854775808.0 && f < 9223372036854775808.0 && (int64_t)f == i;
}
/* ops.rs int_pow on ints; non-zero: what the VM does (a float, an error). */
static int vn_ipow(int64_t b, int64_t e, int64_t *out) {
    if (e < 0) return 1;
    if (e > 4294967295LL) {
        if (b == 0 || b == 1) { *out = b; return 0; }
        if (b == -1) { *out = e % 2 == 0 ? 1 : -1; return 0; }
        return 1;
    }
    uint32_t x = (uint32_t)e;
    if (x == 0) { *out = 1; return 0; }
    int64_t acc = 1;
    for (;;) {
        if (x & 1) {
            if (__builtin_mul_overflow(acc, b, &acc)) return 1;
            if (x == 1) { *out = acc; return 0; }
        }
        x /= 2;
        if (__builtin_mul_overflow(b, b, &b)) return 1;
    }
}
"#;

pub(crate) fn c_type(t: Ty) -> Option<&'static str> {
    match t {
        Ty::Int => Some("int64_t"),
        Ty::Float => Some("double"),
        Ty::Bool | Ty::Null => Some("int"),
        _ => None,
    }
}

pub(crate) fn int_lit(v: i64) -> String {
    if v == i64::MIN {
        "(-9223372036854775807LL - 1)".into()
    } else {
        format!("{v}LL")
    }
}

/// `x` as a double.
fn dbl(x: &str, t: Ty) -> String {
    if t == Ty::Int {
        format!("((double){x})")
    } else {
        x.to_string()
    }
}

pub(crate) fn truthy(x: &str, t: Ty) -> String {
    match t {
        Ty::Int => format!("({x} != 0)"),
        Ty::Float => format!("({x} != 0.0)"),
        Ty::Bool => format!("({x})"),
        _ => "0".into(),
    }
}

/// C for `d = a op b` (`d` of the result's type), as `ops::binop` makes it when it succeeds;
/// a bail (`goto bail`) where it would fail.
pub(crate) fn bin_c(op: BinOp, (a, ta): (&str, Ty), (b, tb): (&str, Ty), d: &str) -> Result<String, Refuse> {
    bin_ty(op, ta, tb)?;
    let both_int = ta == Ty::Int && tb == Ty::Int;
    Ok(match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul if both_int => {
            let f = match op {
                BinOp::Add => "add",
                BinOp::Sub => "sub",
                _ => "mul",
            };
            format!("if (__builtin_{f}_overflow({a}, {b}, &{d})) goto bail;")
        }
        BinOp::Add => format!("{d} = {} + {};", dbl(a, ta), dbl(b, tb)),
        BinOp::Sub => format!("{d} = {} - {};", dbl(a, ta), dbl(b, tb)),
        BinOp::Mul => format!("{d} = {} * {};", dbl(a, ta), dbl(b, tb)),
        BinOp::Div => format!("{{ double x_ = {}, y_ = {}; if (y_ == 0.0) goto bail; {d} = x_ / y_; }}", dbl(a, ta), dbl(b, tb)),
        BinOp::Rem if both_int => format!("{{ int64_t y_ = {b}; if (y_ == 0) goto bail; {d} = vn_irem({a}, y_); }}"),
        BinOp::Rem => format!("{{ double x_ = {}, y_ = {}; if (y_ == 0.0) goto bail; {d} = vn_frem(x_, y_); }}", dbl(a, ta), dbl(b, tb)),
        BinOp::Pow if both_int => format!("if (vn_ipow({a}, {b}, &{d})) goto bail;"),
        BinOp::Pow => format!("{{ double x_ = {}, y_ = {}; if (x_ == 0.0 && y_ < 0.0) goto bail; {d} = pow(x_, y_); }}", dbl(a, ta), dbl(b, tb)),
        BinOp::Eq | BinOp::Ne => {
            let eq = match (ta, tb) {
                (Ty::Int, Ty::Int) | (Ty::Float, Ty::Float) | (Ty::Bool, Ty::Bool) => format!("({a} == {b})"),
                (Ty::Int, Ty::Float) => format!("vn_eq_if({a}, {b})"),
                (Ty::Float, Ty::Int) => format!("vn_eq_if({b}, {a})"),
                (Ty::Null, Ty::Null) => "1".into(),
                _ => "0".into(),
            };
            if op == BinOp::Eq {
                format!("{d} = {eq};")
            } else {
                format!("{d} = !{eq};")
            }
        }
        BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
            let sym = match op {
                BinOp::Lt => "<",
                BinOp::Gt => ">",
                BinOp::Le => "<=",
                _ => ">=",
            };
            match (ta, tb) {
                (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => {
                    // The order of the int and the float, then of a and b.
                    let (i, f, flip) = if ta == Ty::Int { (a, b, false) } else { (b, a, true) };
                    let (less, more) = if flip { ("1", "-1") } else { ("-1", "1") };
                    let test = match op {
                        BinOp::Lt => format!("c_ == {less}"),
                        BinOp::Gt => format!("c_ == {more}"),
                        BinOp::Le => format!("(c_ == {less} || c_ == 0)"),
                        _ => format!("(c_ == {more} || c_ == 0)"),
                    };
                    format!("{{ int c_ = vn_cmp_if({i}, {f}); {d} = {test}; }}")
                }
                _ => format!("{d} = ({a} {sym} {b});"),
            }
        }
        BinOp::In | BinOp::NotIn => return Err(Refuse::Never),
    })
}
