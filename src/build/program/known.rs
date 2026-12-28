//! The C of what the build knows the kind of (INTERNALS 23.2; the proof is typed/infer.rs's): numbers as C
//! numbers, and the items and members of known lists and dicts where they are. There is one version of
//! each, and it looks at no tag. What can fail (an overflow, a division by zero, an item or a key that
//! isn't there) is tested where the run would raise it, and goes to the error.

use super::*;
use infer::{BOOL, BYTES, DICT, FLOAT, INT, LIST, NULL, PLAIN, STR};

/// `kinds` when it is one kind of number (a bool is one here).
pub(super) fn one(kinds: u16) -> Option<u16> {
    matches!(kinds, BOOL | INT | FLOAT).then_some(kinds)
}

/// A number's tag, and the field of a `V` it is in.
pub(super) fn parts(kind: u16) -> (&'static str, &'static str) {
    match kind {
        BOOL => ("T_BOOL", "i"),
        INT => ("T_INT", "i"),
        _ => ("T_FLOAT", "f"),
    }
}

/// The C type of the numbers in a list of that form (v2rt.h's `V2_NUMS`).
pub(super) fn c_type(form: u16) -> &'static str {
    match form {
        BOOL => "_Bool",
        INT => "long long",
        _ => "double",
    }
}

/// The C that puts the number `v` in the C place `to`.
pub(super) fn boxed(to: &str, kind: u16, v: &str) -> String {
    let (tag, field) = parts(kind);
    format!("V2_SET({to}, {tag}, {field}, {v});")
}

/// Whether `arith` has C for `a op b`, each given with its kinds; `a` is no expression for `x op= b`.
fn works(op: BinOp, (ka, a): (u16, Option<&Expr>), (kb, b): (u16, &Expr)) -> bool {
    let numbers = matches!(ka, INT | FLOAT) && matches!(kb, INT | FLOAT);
    // (An int and a float are compared exactly: in C only when a double holds the int.)
    let exact = |e: &Expr| matches!(e.kind, ExprKind::Int(n) if n.unsigned_abs() <= 1 << 53);
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => numbers,
        BinOp::Pow => numbers && (ka == FLOAT || kb == FLOAT || matches!(b.kind, ExprKind::Int(2))),
        BinOp::Eq | BinOp::Ne if ka == BOOL => kb == BOOL,
        BinOp::In | BinOp::NotIn => false,
        _ => numbers && (ka == kb || a.is_some_and(exact) || exact(b)),
    }
}

/// A place in what is a list or a dict for sure, or null (`null`): a C `V *` to that, and which of its
/// items or keys.
pub(super) struct Place {
    of: String,
    /// That object, a C `Obj *`.
    obj: String,
    null: bool,
    key: Key,
    /// Where it always is, unless `of` is null: an item of a list whose length never changes, or a key that its dict
    /// was made with and never loses.
    there: Option<String>,
    /// Of an item, the list's form.
    form: Option<u16>,
    /// Where the program has it.
    at: Span,
    site: usize,
}

enum Key {
    /// The C int of an index, and the list's length when that never changes.
    At(String, Option<usize>),
    /// A C `V *` to a text.
    Text(String),
    /// A written key: its text, where it was found last (`KA`), and whether it is written `o.k`.
    Named { name: String, cell: String, member: bool },
}

impl Place {
    /// The C that finds it, NULL when there is none.
    pub(super) fn find(&self) -> String {
        let obj = &self.obj;
        let find = match (&self.there, &self.key) {
            (Some(there), _) => there.clone(),
            (_, Key::At(i, n)) => match (self.form.map(c_type), n) {
                (None, Some(n)) => format!("v2_ln({obj}, {n}, {i})"),
                (None, None) => format!("v2_li({obj}, {i})"),
                (Some(ty), Some(n)) => format!("v2_num_ln({obj}, sizeof({ty}), {n}, {i})"),
                (Some(ty), None) => format!("v2_num({obj}, sizeof({ty}), {i})"),
            },
            (_, Key::Text(k)) => format!("v2_dt({obj}, {k})"),
            (_, Key::Named { name, cell, .. }) => format!("v2_ds({obj}, {name}, {cell})"),
        };
        if self.null { format!("(({})->t == T_NULL ? NULL : {find})", self.of) } else { find }
    }

    /// Whether it is in a list of numbers.
    pub(super) fn numbers(&self) -> bool {
        self.form.is_some()
    }

    /// The number of `kind` where `p`, what `find` gave, points to: a C place.
    pub(super) fn number(&self, p: &str, kind: u16) -> String {
        match self.form {
            Some(form) => format!("V2_AS({}, {p})", c_type(form)),
            None => format!("{p}->{}", parts(kind).1),
        }
    }

    /// The C that puts the C place `v` under its key, there or not.
    fn put(&self, v: &str) -> String {
        match &self.key {
            Key::At(..) => unreachable!("an index is of an item that is there"),
            Key::Text(k) => format!("v2_put_text({}, {k}, &{v});", self.of),
            Key::Named { name, cell, .. } => format!("v2_put_key({}, {name}, {cell}, &{v});", self.of),
        }
    }

    /// Its key as a C `Str *`, and whether it is written `o.k`; an index has none.
    fn name(&self) -> Option<(String, bool)> {
        match &self.key {
            Key::At(..) => None,
            Key::Text(k) => Some((format!("(Str *)({k})->o"), false)),
            Key::Named { name, member, .. } => Some((name.clone(), *member)),
        }
    }

    /// The C that raises the error of reading it when there is none (`hint`, `flags`: `v2_index_slow`'s).
    fn none(&self, hint: i64, flags: u8) -> String {
        let (of, site) = (&self.of, self.site);
        match (&self.key, self.name()) {
            (Key::At(i, _), _) => format!("v2_no_item({of}, {i}, {site}, {hint}, {flags})"),
            (_, name) => {
                let (name, member) = name.expect("a key");
                format!("v2_no_key({of}, {name}, {site}, {hint}, {})", member as u8)
            }
        }
    }
}

/// `n` in C, when it may be the most there is.
fn size(n: usize) -> String {
    if n == usize::MAX { "SIZE_MAX".into() } else { n.to_string() }
}

/// The key of an item or member that is written out: `d["k"]` and `d.k`.
fn written_key<'e>(key: Result<&'e Expr, &'e Name>) -> Option<&'e str> {
    match key {
        Err(name) => Some(&name.text),
        Ok(Expr { kind: ExprKind::Str(text), .. }) => Some(text),
        Ok(_) => None,
    }
}

impl<'a> Gen<'a> {
    /// The kind of number `e` gives, when `num` has a way of its own to make it.
    pub(super) fn direct(&self, e: &Expr) -> Option<u16> {
        let kinds = |e| self.typed.kinds(e);
        let k = one(kinds(e))?;
        let ok = match &e.kind {
            ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Unary(UnOp::Not, ..) => true,
            ExprKind::Name(_, Loc::Slot { .. }) => self.typed.declared(e),
            ExprKind::Unary(UnOp::Neg, _, x) => kinds(x) == k,
            ExprKind::Binary(op, _, a, b) => Self::null_test(*op, a, b).is_some() || works(*op, (kinds(a), Some(a)), (kinds(b), b)),
            ExprKind::Call { .. } => self.inline(e).is_some(),
            ExprKind::And(a, b) | ExprKind::Or(a, b) => k == BOOL || kinds(a) == k && kinds(b) == k,
            ExprKind::Ternary(_, a, b) => kinds(a) == k && kinds(b) == k,
            _ => self.known_item(e),
        };
        ok.then_some(k)
    }

    /// The other side of `x == null` or `x != null`.
    fn null_test<'e>(op: BinOp, a: &'e Expr, b: &'e Expr) -> Option<&'e Expr> {
        match (op, &a.kind, &b.kind) {
            (BinOp::Eq | BinOp::Ne, _, ExprKind::Null) => Some(a),
            (BinOp::Eq | BinOp::Ne, ExprKind::Null, _) => Some(b),
            _ => None,
        }
    }

    /// Whether `e` is an item or member, by a key that fits, of what is a list or a dict for sure, or null.
    pub(super) fn known_item(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Index { obj, index, .. } => self.known_place(obj, Ok(index)),
            ExprKind::Member { obj, name, optional: false } => self.known_place(obj, Err(name)),
            _ => false,
        }
    }

    fn known_place(&self, obj: &Expr, key: Result<&Expr, &Name>) -> bool {
        let of = self.typed.kinds(obj) & !NULL;
        match (written_key(key), key) {
            (None, Ok(index)) => matches!((of, self.typed.kinds(index)), (LIST, INT) | (DICT, STR)),
            _ => of == DICT,
        }
    }

    /// The number `e` gives, which can only be of `kind`: C to be used once, before the next statement, made
    /// of variables that nothing changes till then. What can fail in it has been tested.
    pub(super) fn num(&mut self, e: &'a Expr, kind: u16) -> String {
        let field = parts(kind).1;
        if self.direct(e).is_none() {
            if kind == BOOL && matches!(e.kind, ExprKind::Binary(..)) {
                return self.truth(e);
            }
            let sp = self.f.sp;
            let r = self.expr(e);
            self.f.sp = sp;
            return self.load(kind, format!("t[{r}].{field}"));
        }
        let kinds = |g: &Self, e| g.typed.kinds(e);
        match &e.kind {
            ExprKind::Name(_, Loc::Slot { hops, index }) => match self.place(*hops, *index) {
                At::Number { var, .. } => var,
                at => {
                    let v = at.lvalue(*index);
                    self.sure(e, &v);
                    let v = format!("{v}.{field}");
                    if matches!(at, At::Reg(..)) { v } else { self.load(kind, v) }
                }
            },
            ExprKind::Unary(UnOp::Not, _, x) => match one(kinds(self, x)) {
                Some(k) => format!("({} == 0)", self.num(x, k)),
                None => self.truth(e),
            },
            ExprKind::Unary(UnOp::Neg, span, x) => {
                let v = self.num(x, kind);
                if kind == FLOAT {
                    return format!("(-{v})");
                }
                let (q, site) = (self.new_q(), self.site(*span));
                self.stop(format!("__builtin_sub_overflow((int64_t)0, {v}, &{q})"), format!("v2_overflow(OP_SUB, {site})"));
                q
            }
            ExprKind::Binary(op, span, a, b) => {
                if let Some(x) = Self::null_test(*op, a, b) {
                    let sp = self.f.sp;
                    let (p, held) = self.holder(x, true);
                    let q = self.load(BOOL, format!("({p})->t {} T_NULL", if *op == BinOp::Eq { "==" } else { "!=" }));
                    self.let_go_of(held);
                    self.f.sp = sp;
                    return q;
                }
                let (ka, kb) = (kinds(self, a), kinds(self, b));
                let x = self.num(a, ka);
                let y = self.num(b, kb);
                self.arith(*op, (ka, x), (kb, y), *span)
            }
            ExprKind::And(..) | ExprKind::Or(..) if kind == BOOL => self.truth(e),
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                let end = self.label();
                let x = self.num(a, kind);
                let n = self.load(kind, x);
                self.line(format!("if ({n} {} 0) goto {end};", if matches!(e.kind, ExprKind::And(..)) { "==" } else { "!=" }));
                let y = self.num(b, kind);
                self.line(format!("{n} = {y};"));
                self.put_label(&end);
                n
            }
            ExprKind::Ternary(c, a, b) => {
                let (n, other, end) = (self.new_n(kind), self.label(), self.label());
                self.branch(c, false, &other);
                let x = self.num(a, kind);
                self.line(format!("{n} = {x}; goto {end};"));
                self.put_label(&other);
                let y = self.num(b, kind);
                self.line(format!("{n} = {y};"));
                self.put_label(&end);
                n
            }
            ExprKind::Index { .. } | ExprKind::Member { .. } => {
                let sp = self.f.sp;
                let (p, held) = self.item(e);
                let n = self.load(kind, self.form_at(e).map_or_else(|| format!("{p}->{field}"), |form| format!("V2_AS({}, {p})", c_type(form))));
                self.let_go_of(held);
                self.f.sp = sp;
                n
            }
            ExprKind::Call { .. } => {
                let sp = self.f.sp;
                let how = self.inline(e).expect("`direct` has it");
                let n = self.inline_number(e, how, kind);
                self.f.sp = sp;
                n
            }
            _ => number(e).expect("a literal").value,
        }
    }

    /// Whether `e` is true, as a C int.
    fn truth(&mut self, e: &'a Expr) -> String {
        let (q, end) = (self.new_q(), self.label());
        self.line(format!("{q} = 0;"));
        self.branch(e, false, &end);
        self.line(format!("{q} = 1;"));
        self.put_label(&end);
        q
    }

    /// `x op y` of two C numbers with their kinds, when it `works`: `at` is where the operator is written.
    fn arith(&mut self, op: BinOp, (ka, x): (u16, String), (kb, y): (u16, String), at: Span) -> String {
        let c = match sign(op) {
            Some((c, true)) => return format!("({x} {c} {y})"),
            Some((c, _)) if op != BinOp::Div => c,
            _ => "",
        };
        if (ka, kb) == (INT, INT) && op != BinOp::Div {
            let (q, site) = (self.new_q(), self.site(at));
            let (how, y) = match op {
                BinOp::Add => ("add", y),
                BinOp::Sub => ("sub", y),
                BinOp::Mul => ("mul", y),
                // (A square: `works`.)
                BinOp::Pow => ("mul", x.clone()),
                _ => {
                    self.stop(format!("{y} == 0"), format!("v2_by_zero({site})"));
                    self.line(format!("{q} = v2_mod({x}, {y});"));
                    return q;
                }
            };
            self.stop(format!("__builtin_{how}_overflow({x}, {y}, &{q})"), format!("v2_overflow({}, {site})", op_name(op)));
            return q;
        }
        let real = |k, v| if k == INT { format!("(double){v}") } else { v };
        let (x, y) = (real(ka, x), real(kb, y));
        let v = if c.is_empty() {
            let y = self.load(FLOAT, y);
            let site = self.site(at);
            let (x, fails) = match op {
                BinOp::Pow => {
                    let x = self.load(FLOAT, x);
                    let fails = format!("{x} == 0.0 && {y} < 0.0");
                    (x, fails)
                }
                _ => (x, format!("{y} == 0.0")),
            };
            self.stop(fails, format!("v2_by_zero({site})"));
            match op {
                BinOp::Div => format!("({x} / {y})"),
                BinOp::Rem => format!("v2_fmod({x}, {y})"),
                _ => format!("v2_fpow({x}, {y})"),
            }
        } else {
            format!("({x} {c} {y})")
        };
        // (Clang takes only so many parentheses in one another.)
        if v.len() > 200 { self.load(FLOAT, v) } else { v }
    }

    /// The form of the list that `e` is an item of.
    fn form_at(&self, e: &Expr) -> Option<u16> {
        if let ExprKind::Index { obj, .. } = &e.kind { self.typed.form(obj) } else { None }
    }

    /// Where the item or member `e` (`known_item`) is, a C `V *` (or to the number, by its list's form), tested to be
    /// there; and the temporaries that hold what it is in, to be let go of after the last use. It stays there until
    /// something runs that can change a list or a dict.
    pub(super) fn item(&mut self, e: &'a Expr) -> (String, Vec<usize>) {
        let (obj, key, at) = match &e.kind {
            ExprKind::Index { obj, index, bracket } => (obj, Ok(&**index), *bracket),
            ExprKind::Member { obj, name, .. } => (obj, Err(name), name.span),
            _ => unreachable!("an item or a member"),
        };
        let (place, held) = self.place_in(obj, key, at, true);
        let hint = if place.null && key.is_ok() { self.hint(index_null_hint(self.sm, obj)) as i64 } else { -1 };
        let none = place.none(hint, index_flags(obj));
        let p = self.found(&place, none);
        if !place.numbers() {
            self.sure(e, &format!("(*{p})"));
        }
        (p, held)
    }

    /// The item or member `e` (`known_item`) into the C place `to`, which holds nothing to let go of.
    pub(super) fn read_item(&mut self, e: &'a Expr, to: &str) {
        let sp = self.f.sp;
        self.kept(|s| {
            let (p, held) = s.item(e);
            s.line(match s.form_at(e) {
                Some(form) => boxed(to, form, &format!("V2_AS({}, {p})", c_type(form))),
                None => format!("v2_copy({p}, &{to});"),
            });
            s.let_go_of(held);
        });
        self.f.sp = sp;
    }

    /// The place `key` of the list or dict `obj` gives, `known_place` has it; and the temporaries as `item`'s.
    /// `still`: nothing runs after that and before the last use that could change a list, a dict or a name.
    pub(super) fn place_in(&mut self, obj: &'a Expr, key: Result<&'a Expr, &'a Name>, at: Span, still: bool) -> (Place, Vec<usize>) {
        let (of, mut held) = self.holder(obj, still && key.map_or(true, |index| self.still(index)));
        let object = self.object_of(obj, &of);
        let site = self.site(at);
        let mut there = None;
        let form = self.typed.form(obj);
        let key = match (written_key(key), key) {
            (None, Ok(index)) if self.typed.kinds(index) == INT => {
                let long = self.typed.lengths(obj);
                if let Some((least, most)) = long {
                    self.fixed(&of, (least, most), "NULL", at);
                    if let ExprKind::Int(i) = index.kind {
                        let i = if i < 0 && least == most { i + most as i64 } else { i };
                        there = (0..least as i64).contains(&i).then(|| match form {
                            Some(form) => format!("V2_NUM({}, {object}, {most}, {i})", c_type(form)),
                            None => format!("V2_ITEM({object}, {most}, {i})"),
                        });
                    }
                }
                Key::At(self.num(index, INT), long.filter(|(least, most)| least == most).map(|n| n.0))
            }
            (None, Ok(index)) => {
                let (k, more) = self.holder(index, still);
                held.extend(more);
                Key::Text(k)
            }
            (text, _) => {
                let text = text.expect("a written key");
                let name = self.s(text);
                let cell = match self.typed.entry(obj, text) {
                    Some((i, most)) => {
                        self.fixed(&of, (i, most), &name, at);
                        there = Some(format!("V2_FIELD({object}, {}, {i})", size(most)));
                        String::new()
                    }
                    None => self.key_at("", &mut Guard::default()),
                };
                Key::Named { name, cell, member: key.is_err() }
            }
        };
        (Place { of, obj: object, null: self.typed.kinds(obj) & NULL != 0, key, there, form, at, site }, held)
    }

    /// In a debug build, what `Plan::lengths` or `Plan::entry` found of the list or dict at the C `V *` `of` is checked.
    fn fixed(&mut self, of: &str, (least, most): (usize, usize), key: &str, at: Span) {
        if cfg!(debug_assertions) {
            let at = self.c_place(at);
            self.line(format!("v2_fixed({of}, {least}, {}, {key}, {at});", size(most)));
        }
    }

    /// `place`'s C `V *` in a variable, or to the error that `none` raises.
    fn found(&mut self, place: &Place, none: String) -> String {
        let p = format!("p[{}]", self.new_p());
        if place.there.is_some() && !place.null {
            self.line(format!("{p} = {};", place.find()));
        } else {
            self.stop(format!("!({p} = {})", place.find()), none);
        }
        p
    }

    /// Where an assignment to `place` finds what it replaces, unless it may be a new key: that isn't null then.
    fn target(&mut self, place: &Place) -> Option<String> {
        if let Key::At(i, _) = &place.key {
            return Some(self.found(place, format!("v2_no_place({}, {i}, {})", place.of, place.site)));
        }
        self.stop_at_null(place);
        let there = place.there.as_ref()?;
        let p = format!("p[{}]", self.new_p());
        self.line(format!("{p} = {there};"));
        Some(p)
    }

    /// Where `e`'s value is, a C `V *`, and the temporaries that hold it if it had to be copied (`still`: as
    /// `place_in`'s).
    pub(super) fn holder(&mut self, e: &'a Expr, still: bool) -> (String, Vec<usize>) {
        if let ExprKind::Name(_, Loc::Slot { hops, index }) = &e.kind {
            let at = self.place(*hops, *index);
            if self.typed.declared(e) && (still || matches!(at, At::Reg(..)) || self.typed.steady(e)) {
                let v = self.value_at(*hops, *index);
                self.sure(e, &v);
                return (format!("&{v}"), Vec::new());
            }
        }
        if still && self.known_item(e) && self.form_at(e).is_none() {
            return self.item(e);
        }
        let r = self.expr(e);
        (format!("&t[{r}]"), vec![r])
    }

    pub(super) fn let_go_of(&mut self, held: impl IntoIterator<Item = usize>) {
        for r in held {
            self.line(format!("v2_rel(&t[{r}]);"));
        }
    }

    /// The C number `v` in a variable of its own.
    pub(super) fn load(&mut self, kind: u16, v: String) -> String {
        let n = self.new_n(kind);
        self.line(format!("{n} = {v};"));
        n
    }

    /// A new C variable for a number of `kind`, as `new_q`'s.
    pub(super) fn new_n(&mut self, kind: u16) -> String {
        if kind != FLOAT {
            return self.new_q();
        }
        format!("x[{}]", take(&mut self.f.nx, &mut self.f.max_x))
    }

    /// To the error when the C test `failed` holds: `why` raises it.
    pub(super) fn stop(&mut self, failed: String, why: String) {
        let fail = self.fail();
        self.line(format!("if ({failed}) {{ {why}; {fail}; }}"));
    }

    // -- assignments -------------------------------------------------------------------------------

    /// `x = value` or `x op= value` when the name can only hold one kind of number: whether it can.
    pub(super) fn set_number(&mut self, n: &'a Name, loc: Loc, op: Option<(BinOp, Span)>, value: &'a Expr) -> bool {
        let Loc::Slot { hops, index } = loc else { return false };
        let Some(k) = one(self.typed.name_kinds(n)).filter(|_| self.typed.settable(n)) else { return false };
        let at = self.place(hops, index);
        // (What x holds is read before the value is worked out, but where that can't change it.)
        let steady = matches!(at, At::Reg(..) | At::Number { .. }) || self.typed.steady(n) || self.still(value);
        let to = match at {
            At::Number { var, .. } => var,
            at => format!("{}.{}", at.lvalue(index), parts(k).1),
        };
        let v = match op {
            None => self.num(value, k),
            Some((op, span)) => {
                let old = if steady { to.clone() } else { self.load(k, to.clone()) };
                self.onto((k, old), op, span, value)
            }
        };
        self.line(format!("{to} = {v};"));
        true
    }

    /// `old op value`, which can only be of `old`'s kind.
    fn onto(&mut self, (k, old): (u16, String), op: BinOp, span: Span, value: &'a Expr) -> String {
        let kv = self.typed.kinds(value);
        if works(op, (k, None), (kv, value)) {
            let v = self.num(value, kv);
            return self.arith(op, (k, old), (kv, v), span);
        }
        let x = self.alloc();
        self.line(boxed(&format!("t[{x}]"), k, &old));
        let r = self.expr(value);
        let hint = null_hint(self.sm, value);
        let site = self.null_site(span, None, Some(hint));
        self.check(format!("v2_bin({}, &t[{x}], &t[{r}], {site}, -1, -1, &t[{x}])", op_name(op)));
        self.sure_kinds(k, infer::ALL, span, &format!("t[{x}]"));
        self.load(k, format!("t[{x}].{}", parts(k).1))
    }

    /// `o[i] = value`, `o.k = value` or `op=` on them when `o` is a list or a dict for sure, for an `op` with one kind of
    /// number there: whether it is done. `at` is where the key is written.
    pub(super) fn set_item(&mut self, obj: &'a Expr, key: Result<&'a Expr, &'a Name>, at: Span, op: Option<(BinOp, Span)>, value: &'a Expr) -> bool {
        let there = self.typed.place_kinds(obj);
        if !self.known_place(obj, key) || op.is_some() && one(there).is_none() {
            return false;
        }
        let still = self.still(value);
        let (place, held) = self.place_in(obj, key, at, still);
        let kinds = self.typed.kinds(value);
        if let Some((op, span)) = op {
            let k = one(there).expect("a number");
            // (Its error has no hint.)
            let p = self.found(&place, place.none(-1, 0));
            self.sure_there(&place, there, &p);
            let old = self.load(k, place.number(&p, k));
            let v = self.onto((k, old), op, span, value);
            if still {
                self.line(format!("{} = {v};", place.number(&p, k)));
            } else {
                // The value may have moved it.
                self.put_number(&place, there, k, v);
            }
        } else if let Some(k) = one(kinds) {
            let v = self.num(value, k);
            self.put_number(&place, there, k, v);
        } else {
            let v = self.expr(value);
            if let Some(p) = self.target(&place) {
                if kinds & !(PLAIN | STR | BYTES) != 0 {
                    self.line(format!("v2_stored({}, t[{v}].t);", place.obj));
                }
                self.line(format!("v2_replace({p}, &t[{v}]);"));
            } else {
                let put = place.put(&format!("t[{v}]"));
                self.line(put);
            }
        }
        self.let_go_of(held);
        true
    }

    /// The number `v` into `place`, where a value of the kinds `there` is, or, in a dict, may be none.
    fn put_number(&mut self, place: &Place, there: u16, kind: u16, v: String) {
        let v = self.load(kind, v);
        let set = |p: &str| match there {
            // (Over one of its own kind.)
            _ if there == kind || place.numbers() => format!("{} = {v};", place.number(p, kind)),
            _ if there & !PLAIN == 0 => boxed(&format!("(*{p})"), kind, &v),
            _ => format!("{{ V n; {} v2_replace({p}, &n); }}", boxed("n", kind, &v)),
        };
        if let Some(p) = self.target(place) {
            self.sure_there(place, there, &p);
            self.line(set(&p));
        } else {
            let p = format!("p[{}]", self.new_p());
            self.line(format!("if (({p} = {})) {{", place.find()));
            self.sure_there(place, there, &p);
            self.line(set(&p));
            self.line(format!("}} else {{ V n; {} {} }}", boxed("n", kind, &v), place.put("n")));
        }
    }

    /// In a debug build, a value that an assignment to `place` finds, at `p`, is checked to be of `kinds`.
    fn sure_there(&mut self, place: &Place, kinds: u16, p: &str) {
        if !place.numbers() {
            self.sure_kinds(kinds, infer::ALL, place.at, &format!("(*{p})"));
        }
    }

    /// To the error of setting a key of null, when `place` is in that.
    fn stop_at_null(&mut self, place: &Place) {
        if let Some((name, member)) = place.name().filter(|_| place.null) {
            let (of, site) = (&place.of, place.site);
            self.stop(format!("({of})->t == T_NULL"), format!("v2_no_set({of}, {name}, {site}, {})", member as u8));
        }
    }
}
