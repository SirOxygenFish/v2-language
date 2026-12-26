//! Calls the build knows all about (INTERNALS 23.2): of the only function a name can hold, of a builtin, or
//! of a method of what can only be one kind of value. They go straight to the C function, which leaves the
//! arguments to its caller, or C does the work where the call is: `len`, `push`, `pop`, `get` and the builtins of numbers.

use super::known::{boxed, c_type, parts};
use super::*;
use crate::runtime::call::ParamSpec;
use infer::{BYTES, DICT, FLOAT, INT, LIST, PLAIN, STR};

/// A call whose work C does in place, with its arguments.
pub(super) enum Inline<'e> {
    Len(&'e Expr),
    Abs(&'e Expr),
    /// `max` or `min` of two numbers of one kind: C's `>` or `<`.
    Most(&'e Expr, &'e Expr, char),
    Div(&'e Expr, &'e Expr),
    Int(&'e Expr),
    Float(&'e Expr),
    Round(&'e Expr),
    /// `str` of an int.
    Digits(&'e Expr),
    Push(&'e Expr, &'e Expr),
    Pop(&'e Expr),
    /// `get` of a list or a dict: its key, and the default.
    Get(&'e Expr, &'e Expr, Option<&'e Expr>),
}

/// A call that goes straight to a C function of the runtime.
struct Direct<'e> {
    f: String,
    /// The value whose method it is.
    of: Option<&'e Expr>,
    params: &'static [ParamSpec],
    given: Vec<(usize, &'e Expr)>,
    /// It may run the program's code.
    runs: bool,
    site: Span,
    /// The form of the list it gives (`Plan::packs`).
    form: Option<u16>,
}

/// Arguments put in place for a function that leaves them to its caller.
#[derive(Default)]
struct Placed {
    /// The C `V *` to the first.
    at: String,
    /// The C to run right before the call, right after it, and once it has gone well.
    lend: String,
    after: String,
    release: String,
}

/// Each argument of a call with its parameter's place, when the call is right.
fn bound<'e>(params: &[ParamSpec], args: &'e [Arg]) -> Option<Vec<(usize, &'e Expr)>> {
    let mut to: Vec<(usize, &Expr)> = Vec::new();
    for a in args {
        let (at, x) = match a {
            Arg::Pos(x) => (to.len(), x),
            Arg::Named(name, x) => (params.iter().position(|p| *p.name == *name.text)?, x),
            Arg::Spread(_) => return None,
        };
        if at >= params.len() || params[at].rest || to.iter().any(|t| t.0 == at) {
            return None;
        }
        to.push((at, x));
    }
    let given = |(i, p): (usize, &ParamSpec)| p.default.is_some() || to.iter().any(|t| t.0 == i);
    params.iter().enumerate().all(given).then_some(to)
}

/// The name of a kind with methods in the runtime's C, and its methods.
fn methods_of(kind: u16) -> Option<(&'static str, &'static [MethodDef])> {
    Some(match kind {
        STR => ("str", STR_METHODS),
        BYTES => ("bytes", BYTES_METHODS),
        LIST => ("list", LIST_METHODS),
        DICT => ("dict", DICT_METHODS),
        _ => return None,
    })
}

impl<'a> Gen<'a> {
    /// The method that `e` calls, when that can only be one of a kind of value; and that kind's name in C.
    fn method<'e>(&self, e: &'e Expr) -> Option<(&'static str, &'static MethodDef, &'e Expr)> {
        let ExprKind::Call { callee, .. } = &e.kind else { return None };
        let ExprKind::Member { obj, name, optional: false } = &callee.kind else { return None };
        let (ty, table) = methods_of(self.typed.kinds(obj))?;
        let m = table.iter().find(|m| m.name == &*name.text)?;
        self.typed.plain_method(e).then_some((ty, m, obj))
    }

    /// What `e` is when C can do it in place, going by the kinds of its arguments.
    pub(super) fn inline<'e>(&self, e: &'e Expr) -> Option<Inline<'e>> {
        let ExprKind::Call { callee, args, .. } = &e.kind else { return None };
        let kinds = |e| self.typed.kinds(e);
        if let Some((_, m, obj)) = self.method(e) {
            return match (m.name, args.as_slice()) {
                ("push", [Arg::Pos(x)]) => Some(Inline::Push(obj, x)),
                ("pop", []) => Some(Inline::Pop(obj)),
                ("get", _) => {
                    let given = bound(m.params, args)?;
                    let of = |i| given.iter().find(|t| t.0 == i).map(|t| t.1);
                    let key = of(0)?;
                    let fits = kinds(key) == if kinds(obj) == LIST { INT } else { STR };
                    // (Worked out in the order they are written.)
                    (fits && given[0].0 == 0).then(|| Inline::Get(obj, key, of(1)))
                }
                _ => None,
            };
        }
        let ExprKind::Name(name, Loc::Builtin(_)) = &callee.kind else { return None };
        let number = |k| matches!(k, INT | FLOAT);
        Some(match (&**name, args.as_slice()) {
            ("len", [Arg::Pos(x)]) => Inline::Len(x),
            ("abs", [Arg::Pos(x)]) if number(kinds(x)) => Inline::Abs(x),
            ("int", [Arg::Pos(x)]) if number(kinds(x)) => Inline::Int(x),
            ("float", [Arg::Pos(x)]) if number(kinds(x)) => Inline::Float(x),
            ("round", [Arg::Pos(x)]) if number(kinds(x)) => Inline::Round(x),
            ("str", [Arg::Pos(x)]) if kinds(x) == INT => Inline::Digits(x),
            ("max", [Arg::Pos(x), Arg::Pos(y)]) if number(kinds(x)) && kinds(x) == kinds(y) => Inline::Most(x, y, '>'),
            ("min", [Arg::Pos(x), Arg::Pos(y)]) if number(kinds(x)) && kinds(x) == kinds(y) => Inline::Most(x, y, '<'),
            ("div", [Arg::Pos(x), Arg::Pos(y)]) if (kinds(x), kinds(y)) == (INT, INT) => Inline::Div(x, y),
            _ => return None,
        })
    }

    /// Whether the call `e` runs nothing of the program's, and nothing that changes a list or a dict, given that
    /// what its arguments are worked out from is `still` and holds nothing of another language.
    pub(super) fn quiet(&self, e: &Expr) -> bool {
        let ExprKind::Call { callee, .. } = &e.kind else { return false };
        match self.method(e) {
            Some((ty, m, _)) => matches!(ty, "str" | "bytes") || QUIET_METHODS.contains(&m.name),
            None => matches!(&callee.kind, ExprKind::Name(n, Loc::Builtin(_)) if QUIET.contains(&&**n)),
        }
    }

    /// The number that the call `e` gives, of `kind`, as `num`'s.
    pub(super) fn inline_number(&mut self, e: &'a Expr, how: Inline<'a>, kind: u16) -> String {
        let ExprKind::Call { callee, .. } = &e.kind else { unreachable!("a call") };
        let field = parts(kind).1;
        let one = |s: &mut Self, x: &'a Expr| {
            let k = s.typed.kinds(x);
            let v = s.num(x, k);
            (k, s.load(k, v))
        };
        // (What an int64_t holds, once its fraction is cut off.)
        let fits = |v: &str| format!("!({v} >= -0x1p63 && {v} < 0x1p63)");
        match how {
            Inline::Len(x) => {
                let (p, held) = self.holder(x, true);
                let o = self.object_of(x, &p);
                let n = match self.typed.kinds(x) {
                    LIST => self.load(INT, format!("(int64_t)((List *){o})->len")),
                    DICT => self.load(INT, format!("(int64_t)((Dict *){o})->n")),
                    STR => self.load(INT, format!("v2_chars((Str *){o})")),
                    BYTES => self.load(INT, format!("(int64_t)((Bytes *){o})->len")),
                    _ => {
                        let n = self.load(INT, format!("v2_len({p})"));
                        let (site, fail) = (self.site(callee.span), self.fail());
                        self.line(format!("if ({n} < 0) {{ V z; v2_copy({p}, &z); if (v2_call_builtin({}, &z, 1, {site}, &z)) {fail}; {n} = z.i; }}", self.builtin_c["len"]));
                        n
                    }
                };
                self.let_go_of(held);
                n
            }
            Inline::Abs(x) => match one(self, x) {
                (INT, v) => {
                    self.stop_builtin(format!("{v} == INT64_MIN"), callee, &[(INT, &v)]);
                    format!("({v} < 0 ? -{v} : {v})")
                }
                (_, v) => format!("__builtin_fabs({v})"),
            },
            Inline::Most(x, y, c) => {
                let ((_, x), (_, y)) = (one(self, x), one(self, y));
                format!("({y} {c} {x} ? {y} : {x})")
            }
            Inline::Div(x, y) => {
                let ((_, x), (_, y)) = (one(self, x), one(self, y));
                self.stop_builtin(format!("{y} == 0 || ({y} == -1 && {x} == INT64_MIN)"), callee, &[(INT, &x), (INT, &y)]);
                format!("v2_div({x}, {y})")
            }
            Inline::Int(x) | Inline::Round(x) => match one(self, x) {
                (INT, v) => v,
                (_, v) => {
                    let whole = if matches!(how, Inline::Round(_)) { self.load(FLOAT, format!("__builtin_rint({v})")) } else { v.clone() };
                    self.stop_builtin(fits(&whole), callee, &[(FLOAT, &v)]);
                    format!("(int64_t){whole}")
                }
            },
            Inline::Float(x) => match one(self, x) {
                (INT, v) => format!("(double){v}"),
                (_, v) => v,
            },
            Inline::Pop(xs) => {
                let (l, held) = self.last(xs, callee);
                let n = self.load(kind, match self.typed.form(xs) {
                    Some(form) => format!("(({} *)V2_NUMS({l}))[--{l}->len]", c_type(form)),
                    None => format!("{l}->items[--{l}->len].{field}"),
                });
                self.let_go_of(held);
                n
            }
            Inline::Get(of, key, default) => {
                let default = default.expect("without one, null is a kind too");
                let (place, held) = self.place_in(of, Ok(key), e.span, self.still(default));
                let d = self.num(default, kind);
                let p = self.looked_up(&place, e);
                let n = self.load(kind, format!("{p} ? {} : {d}", place.number(&p, kind)));
                self.let_go_of(held);
                n
            }
            Inline::Push(..) | Inline::Digits(_) => unreachable!("they give no number"),
        }
    }

    /// `e`'s value straight into the C place `to`, which holds nothing to let go of, when `e` is a call the build knows
    /// all about: whether it is. (`optional`: one in an `a?.b`, whose object may hold the `?.`.)
    pub(super) fn known_call(&mut self, e: &'a Expr, to: &str, optional: bool) -> bool {
        let ExprKind::Call { callee, args, .. } = &e.kind else { return false };
        let sp = self.f.sp;
        let done = if let Some((d, env, given)) = self.known(callee, args) {
            self.call_known(d, &env, given, callee, to);
            true
        } else if optional {
            false
        } else if let Some(how) = self.inline(e) {
            self.kept(|s| s.inline_value(e, how, to))
        } else if let Some(d) = self.direct_call(e) {
            self.kept(|s| s.call_direct(d, to));
            true
        } else {
            false
        };
        self.f.sp = sp;
        if done {
            self.sure(e, to);
        }
        done
    }

    /// The value of an `inline` call that gives no number, into `to`: whether C does it.
    fn inline_value(&mut self, e: &'a Expr, how: Inline<'a>, to: &str) -> bool {
        let ExprKind::Call { callee, .. } = &e.kind else { unreachable!("a call") };
        match how {
            Inline::Digits(x) => {
                let v = self.num(x, INT);
                self.line(format!("V2_LIT({to}, T_STR, v2_str_int({v}));"));
            }
            Inline::Push(xs, x) => {
                self.push(xs, x);
                self.line(format!("V2_SET({to}, T_NULL, i, 0);"));
            }
            Inline::Pop(xs) => {
                let (l, held) = self.last(xs, callee);
                self.line(match self.typed.form(xs) {
                    Some(form) => boxed(to, form, &format!("(({} *)V2_NUMS({l}))[--{l}->len]", c_type(form))),
                    None => format!("v2_put(&{to}, {l}->items[--{l}->len]);"),
                });
                self.let_go_of(held);
            }
            Inline::Get(of, key, default) => {
                // A default that is written out is made only when it is needed.
                let late = default.is_none_or(|d| super::super::carried::literal(d).is_some() || matches!(&d.kind, ExprKind::Dict(es) if es.is_empty()));
                let (place, held) = self.place_in(of, Ok(key), e.span, late || default.is_some_and(|d| self.still(d)));
                let v = default.filter(|_| !late).map(|d| self.expr(d));
                let p = self.looked_up(&place, e);
                let copy = match self.typed.form(of) {
                    Some(form) => boxed(to, form, &place.number(&p, form)),
                    None => format!("v2_copy({p}, &{to});"),
                };
                self.line(format!("if ({p}) {{ {copy} }} else {{"));
                match (default, v) {
                    (_, Some(v)) => self.line(format!("v2_put(&{to}, t[{v}]); t[{v}].t = T_NULL;")),
                    (Some(d), None) => self.put(d, to),
                    (None, None) => self.line(format!("V2_SET({to}, T_NULL, i, 0);")),
                }
                self.line("}");
                self.let_go_of(v);
                self.let_go_of(held);
            }
            _ => return false,
        }
        true
    }

    /// `xs.push(x)` of what is a list for sure, as a statement: whether `e` is that.
    pub(super) fn push_statement(&mut self, e: &'a Expr) -> bool {
        let Some(Inline::Push(xs, x)) = self.inline(e) else { return false };
        self.push(xs, x);
        true
    }

    fn push(&mut self, xs: &'a Expr, x: &'a Expr) {
        let (l, held) = self.holder(xs, self.still(x));
        let l = self.object_of(xs, &l);
        let kinds = self.typed.kinds(x);
        let p = format!("p[{}]", self.new_p());
        if let Some(k) = known::one(kinds) {
            let v = self.num(x, k);
            self.line(match self.typed.form(xs).map(c_type) {
                Some(ty) => format!("{p} = v2_num_room((List *){l}, sizeof({ty})); V2_AS({ty}, {p}) = {v};"),
                None => format!("{p} = v2_room((List *){l}); {}", boxed(&format!("(*{p})"), k, &v)),
            });
        } else {
            let v = self.expr(x);
            if kinds & !(PLAIN | STR | BYTES) != 0 {
                self.line(format!("v2_stored({l}, t[{v}].t);"));
            }
            self.line(format!("{p} = v2_room((List *){l}); v2_put({p}, t[{v}]); t[{v}].t = T_NULL;"));
        }
        self.let_go_of(held);
    }

    /// The C `List *` of `xs`, which `callee` pops from: tested not to be empty.
    fn last(&mut self, xs: &'a Expr, callee: &Expr) -> (String, Vec<usize>) {
        let ExprKind::Member { name, .. } = &callee.kind else { unreachable!("a method") };
        let (p, held) = self.holder(xs, true);
        let (l, site) = (format!("((List *){})", self.object_of(xs, &p)), self.site(name.span));
        self.stop(format!("!{l}->len"), format!("v2_no_pop({site})"));
        (l, held)
    }

    /// What `get` finds at `place`, NULL for nothing, in a C variable.
    fn looked_up(&mut self, place: &known::Place, e: &Expr) -> String {
        let p = format!("p[{}]", self.new_p());
        self.line(format!("{p} = {};", place.find()));
        if cfg!(debug_assertions) && !place.numbers() {
            self.line(format!("if ({p})"));
            self.sure_kinds(self.typed.kinds(e), self.typed.item_kinds(e), e.span, &format!("(*{p})"));
            self.line(";");
        }
        p
    }

    /// To the error that the builtin `callee` raises for these numbers, when the C test `failed` holds.
    fn stop_builtin(&mut self, failed: String, callee: &Expr, args: &[(u16, &str)]) {
        let ExprKind::Name(name, _) = &callee.kind else { unreachable!("a builtin") };
        let (site, n) = (self.site(callee.span), args.len());
        let set: String = args.iter().enumerate().map(|(i, (k, v))| boxed(&format!("z[{i}]"), *k, v)).collect();
        self.stop(failed, format!("V z[{n}]; {set} v2_call_builtin({}, z, {n}, {site}, z)", self.builtin_c[&**name]));
    }

    /// The C function that `e` calls, when the build knows it and its arguments fit.
    fn direct_call<'e>(&self, e: &'e Expr) -> Option<Direct<'e>> {
        let ExprKind::Call { callee, args, .. } = &e.kind else { return None };
        if let Some((ty, m, obj)) = self.method(e) {
            let ExprKind::Member { name, .. } = &callee.kind else { unreachable!("a method") };
            let form = self.typed.packs(e);
            let f = match (ty, m.name) {
                ("list", "map") | ("dict", "values") if form.is_some() => format!("v2_{}_nums", m.name),
                _ => format!("v2m_{ty}_{}", m.name),
            };
            return Some(Direct { f, of: Some(obj), params: m.params, given: bound(m.params, args)?, runs: m.runs, site: name.span, form });
        }
        let ExprKind::Name(name, Loc::Builtin(i)) = &callee.kind else { return None };
        let params = BUILTINS[*i as usize].params;
        Some(Direct { f: format!("v2b_{name}"), of: None, params, given: bound(params, args)?, runs: true, site: callee.span, form: self.typed.packs(e) })
    }

    fn call_direct(&mut self, d: Direct<'a>, to: &str) {
        let still = !d.runs && d.given.iter().all(|(_, x)| self.still(x));
        let of = d.of.map(|x| self.holder(x, still));
        let base = self.f.sp;
        let mut placed = self.place_args(&d.given, &vec![true; d.params.len()], &[]);
        for (i, p) in d.params.iter().enumerate().filter(|(i, _)| !d.given.iter().any(|t| t.0 == *i)) {
            let at = format!("t[{}]", base + i);
            match p.default.map(|d| d()) {
                Some(Value::Bool(b)) => self.line(format!("V2_SET({at}, T_BOOL, i, {});", b as u8)),
                Some(Value::Int(n)) => self.line(format!("V2_SET({at}, T_INT, i, {});", int_lit(n))),
                Some(Value::Str(s)) => {
                    let s = self.s(&s);
                    self.line(format!("V2_LIT({at}, T_STR, {s});"));
                    let _ = write!(placed.after, "{at}.t = T_NULL; ");
                }
                _ => self.line(format!("{at}.t = T_NULL;")),
            }
        }
        let site = self.site(d.site);
        let (own, held) = of.map_or((String::new(), Vec::new()), |(p, held)| (format!("{p}, "), held));
        let (form, pack) = match d.form.map(|form| parts(form).0) {
            Some(form) if d.f.ends_with("_nums") => (format!(", {form}"), None),
            form => (String::new(), form),
        };
        let call = format!("{}({own}{}, {site}, &{to}{form}) && v2_raise({site})", d.f, placed.at);
        self.run(placed, call);
        if let Some(form) = pack {
            self.line(format!("v2_pack(&{to}, {form});"));
        }
        self.let_go_of(held);
    }

    /// The builtin a call names, when its arguments (at least one) are all by position and none
    /// asks for `comma_hint`'s look at them.
    pub(super) fn plain_builtin(&self, callee: &Expr, args: &[Arg]) -> Option<usize> {
        let ExprKind::Name(_, Loc::Builtin(i)) = &callee.kind else { return None };
        let number = |a: &&Arg| matches!(a, Arg::Pos(Expr { kind: ExprKind::Int(_) | ExprKind::Float(_), .. }));
        if args.is_empty() || !args.iter().all(|a| matches!(a, Arg::Pos(_))) || args.iter().filter(number).count() > 1 {
            return None;
        }
        Some(self.builtin_c[BUILTINS[*i as usize].name])
    }

    /// The function a call names, when the program can call no other there and the call is right (`given`:
    /// each argument and the parameter it is for, the literals of those left out after them), and
    /// the frame it was made in.
    #[allow(clippy::type_complexity)]
    fn known(&self, callee: &Expr, args: &'a [Arg]) -> Option<(&'a FuncDecl, String, Vec<(usize, &'a Expr)>)> {
        let ExprKind::Name(_, Loc::Slot { hops, index }) = &callee.kind else { return None };
        let d = self.typed.known(callee).filter(|d| d.rest.is_none())?;
        let env = match self.place(*hops, *index) {
            At::Heap(env) => env,
            _ => self.env(),
        };
        let given = super::super::typed::Plan::given(d, args)?;
        given[args.len()..].iter().all(|(_, x)| super::super::carried::literal(x).is_some()).then_some((d, env, given))
    }

    /// Where a name's value is, when it stays there as long as a call goes on.
    fn lent(&self, e: &Expr) -> Option<String> {
        let ExprKind::Name(_, Loc::Slot { hops, index }) = &e.kind else { return None };
        let at = self.place(*hops, *index);
        let stays = self.typed.declared(e) && (matches!(at, At::Reg(..)) || matches!(at, At::Heap(_)) && self.typed.steady(e));
        stays.then(|| at.lvalue(*index))
    }

    /// The call of a `known` function, straight to its C, its value into `to`. The arguments stay the caller's.
    fn call_known(&mut self, d: &'a FuncDecl, env: &str, given: Vec<(usize, &'a Expr)>, callee: &Expr, to: &str) {
        let fsym = self.func(d);
        let ExprKind::Name(name, Loc::Slot { hops, index }) = &callee.kind else { unreachable!("a known callee is a name") };
        if cfg!(debug_assertions) {
            let at = self.place(*hops, *index).lvalue(*index);
            self.line(format!("v2_known(&{at}, {fsym}, {env});"));
        }
        let direct = sealed(d);
        let held = self.typed.function_slots(d);
        let (keeps, frees): (Vec<bool>, Vec<Held>) = (0..d.params.len()).map(|i| (direct && self.typed.keeps(d, i), if direct { held[i] } else { Held::Plain })).unzip();
        let placed = self.place_args(&given, &keeps, &frees);
        let name = self.s(name);
        let site = self.site(callee.span);
        self.check(format!("v2_enter_in({name}, {site})"));
        let call = if direct { format!("{}({env}", fsym.replace("&FN", "fx")) } else { format!("v2_framed({fsym}, {env}") };
        let call = format!("v2_left({call}, {}, &{to}))", placed.at);
        self.run(placed, call);
    }

    /// Puts arguments (`given`, each with its parameter's place) into the temporaries after the current top, in the
    /// order they are written. One that is a name's value, or one that stays where it is, is lent, with no count, to a
    /// parameter the function never assigns to (`keeps`). The caller lets go of the others after the call, but of a
    /// parameter's own value only if it `frees`.
    fn place_args(&mut self, given: &[(usize, &'a Expr)], keeps: &[bool], frees: &[Held]) -> Placed {
        let (base, end) = (self.f.sp, self.f.sp + keeps.len());
        self.f.max_t = self.f.max_t.max(end);
        let mut out = Placed { at: if keeps.is_empty() { "NULL".into() } else { format!("&t[{base}]") }, ..Placed::default() };
        if let ([(0, x)], [true]) = (given, keeps) {
            // (The only one: where it is.)
            if let Some(from) = self.lent(x) {
                out.at = format!("&{from}");
                return out;
            }
            if self.lent_item(x) {
                out.at = self.lend_item(x, base, &mut out.after);
                self.f.sp = end;
                return out;
            }
        }
        let mut next = 0;
        for &(i, x) in given {
            let to = format!("t[{}]", base + i);
            if let Some(from) = self.lent(x).filter(|_| keeps[i]) {
                if cfg!(debug_assertions) {
                    let _ = write!(out.after, "v2_lent(&{to}, &{from}); ");
                }
                let _ = write!(out.after, "{to}.t = T_NULL; ");
                let _ = write!(out.lend, "v2_put(&{to}, {from}); ");
                continue;
            }
            if keeps[i] && self.lent_item(x) {
                self.f.sp = end;
                let from = self.lend_item(x, base + i, &mut out.after);
                let _ = write!(out.after, "{to}.t = T_NULL; ");
                let _ = write!(out.lend, "v2_put(&{to}, *{from}); ");
                next = next.max(i + 1);
                continue;
            }
            if keeps[i] && matches!(x.kind, ExprKind::Str(_)) {
                let _ = write!(out.after, "{to}.t = T_NULL; ");
            } else if let Some(end) = if keeps[i] { self.typed.held(x) } else { frees[i] }.end() {
                let _ = write!(out.release, "v2_rel{end}(&{to}); ");
            }
            self.f.sp = end;
            if i >= next {
                self.expr_into(x, base + i);
                next = i + 1;
            } else {
                // One out of order (by name): what makes a value may use every place after its own.
                let v = self.expr(x);
                self.line(format!("v2_put(&t[{}], t[{v}]); t[{v}].t = T_NULL;", base + i));
            }
        }
        self.f.sp = end;
        out
    }

    /// The C `call`, true when it failed, with the arguments `placed` for it.
    fn run(&mut self, placed: Placed, call: String) {
        if placed.after.is_empty() {
            self.check(call);
        } else {
            let fail = self.fail();
            self.line(format!("{{ {}int e = {call}; {}if (e) {fail}; }}", placed.lend, placed.after));
        }
        if !placed.release.is_empty() {
            self.line(placed.release.trim_end());
        }
    }
}

/// Builtins, and methods of lists and dicts, that change nothing and run no code of the program (`quiet`).
const QUIET: &[&str] = &["len", "type", "str", "int", "float", "bool", "min", "max", "sum", "abs", "round", "div"];
const QUIET_METHODS: &[&str] = &["get", "index_of", "copy", "keys", "values"];
