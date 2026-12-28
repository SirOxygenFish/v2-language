//! Values used where they are (INTERNALS 23.2): a name, a loop's variable or a call's argument that something else
//! holds for as long as it is in use (typed/infer/holds.rs's proof) is lent the value, not counted. Debug builds count
//! it all the same, in the name's place in `L` or a temporary, and check at the end that something else still has it.

use super::*;
use infer::{DICT, LIST, NULL, PLAIN};

/// The C variable of a name that is lent its value and whose place would be `slot`: `b3` for `L[3]`.
pub(super) fn lent_var(slot: &str) -> String {
    format!("b{}", slot.trim_start_matches("L[").trim_end_matches(']'))
}

impl<'a> Gen<'a> {
    /// Whether `e` is a name that is there, or an item or a member of such a one, found with nothing made but a key.
    fn rooted(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Name(_, Loc::Slot { .. }) => self.typed.declared(e),
            ExprKind::Index { obj, index, .. } => self.known_item(e) && self.still(index) && self.rooted(obj),
            ExprKind::Member { obj, .. } => self.known_item(e) && self.rooted(obj),
            _ => false,
        }
    }

    /// `held`, how a scope's names are kept, with those its statements declare that can be lent their values.
    pub(super) fn lending(&self, held: Rc<[Held]>, stmts: &[Stmt]) -> Rc<[Held]> {
        let lent = |s: &Stmt| match &s.kind {
            StmtKind::Let(n, Some(e)) | StmtKind::Const(n, e) => self.lendable(n, held[n.slot as usize]) && self.rooted(e) && self.typed.stays(e, n),
            _ => false,
        };
        let slots: Vec<u32> = stmts.iter().filter(|s| lent(s)).map(|s| if let StmtKind::Let(n, _) | StmtKind::Const(n, _) = &s.kind { n.slot } else { unreachable!("a declaration") }).collect();
        if slots.is_empty() {
            return held;
        }
        held.iter().enumerate().map(|(i, h)| if slots.contains(&(i as u32)) { Held::Lent } else { *h }).collect()
    }

    /// Whether the name declared at `n`, kept as `held`, would have to count its value and never gets another.
    fn lendable(&self, n: &Name, held: Held) -> bool {
        matches!(held, Held::Value | Held::Flat) && self.typed.settled(n)
    }

    /// The name of slot `slot`, declared now, when it is lent its value: whether it is.
    pub(super) fn lend_name(&mut self, slot: u32, e: &'a Expr) -> bool {
        if !self.is_lent(slot) {
            return false;
        }
        let sp = self.f.sp;
        let (p, held) = self.holder(e, true);
        self.lend(slot, &format!("(*{p})"));
        self.let_go_of(held);
        self.f.sp = sp;
        true
    }

    fn is_lent(&self, slot: u32) -> bool {
        matches!(self.f.scopes.last(), Some(Sc::Reg { held, .. }) if held[slot as usize] == Held::Lent)
    }

    /// The C place `from` lent to the name of slot `slot`.
    fn lend(&mut self, slot: u32, from: &str) {
        let Some(Sc::Reg { base, args, .. }) = self.f.scopes.last() else { unreachable!("a C variable") };
        let own = format!("L[{}]", base + slot as usize - args);
        let var = lent_var(&own);
        self.line(format!("v2_put(&{var}, {from});"));
        if cfg!(debug_assertions) {
            self.line(format!("v2_copy(&{var}, &{own}); {own}.konst = V2_LENT;"));
        } else {
            self.seen(&own);
        }
        self.f.lent.insert(var);
        self.has_value(0, slot);
    }

    /// A loop over what is a list or a dict for sure and stays the same in it: by place, with no copy of it, and its
    /// names are lent what is there. Whether it is one. A list that may change, or be null, is copied first.
    pub(super) fn over(&mut self, s: &Stmt, first: &'a Name, second: Option<&'a Name>, e: &'a Expr, body: &'a Body, labels: [&str; 3]) -> bool {
        let kinds = self.typed.kinds(e);
        let same = matches!(kinds, LIST | DICT) && self.typed.same(e, s);
        if !same && kinds & !NULL != LIST || pairs_texts(self.sm, e, first, second).is_some() {
            return false;
        }
        let [top, cont, brk] = labels;
        let sp = self.f.sp;
        let stays = same && self.rooted(e) && self.typed.stays(e, s);
        let (of, held) = if stays {
            self.holder(e, true)
        } else {
            let r = self.alloc();
            self.expr_into(e, r);
            if !same {
                let (it, site, hint) = (self.new_iter(), self.site(e.span), self.hint(loop_null_hint(self.sm, e)));
                self.check(format!("v2_iter_init(&t[{r}], &it[{it}], {site}, {hint}, NULL, NULL)"));
            }
            (format!("&t[{r}]"), Vec::new())
        };
        let (p, k) = (format!("p[{}]", self.new_p()), self.new_range());
        let o = self.object_of(e, &of);
        let form = self.typed.form(e);
        self.line(match kinds {
            DICT => format!("{p} = (V *)((Dict *){o})->e; ri[{k}] = 0; re[{k}] = ((Dict *){o})->used;"),
            _ => {
                let items = if form.is_some() { format!("V2_NUMS((List *){o})") } else { format!("((List *){o})->items") };
                format!("{p} = {items}; ri[{k}] = 0; re[{k}] = (int64_t)((List *){o})->len;")
            }
        });
        self.let_go_of(held);
        self.f.sp = if stays { sp } else { sp + 1 };
        self.put_label(top);
        self.line(format!("if (ri[{k}] >= re[{k}]) goto {brk};"));
        let entry = format!("V2_ENT({p}, ri[{k}])");
        if kinds == DICT {
            // (A place whose key was removed.)
            self.line(format!("if (!{entry}.k) goto {cont};"));
        }
        let mut sc = self.open(body);
        if let Sc::Reg { held, .. } = &mut sc {
            *held = held.iter().enumerate().map(|(i, h)| {
                let own = [Some(first), second].into_iter().flatten().find(|n| n.slot == i as u32);
                if own.is_some_and(|n| self.lendable(n, *h)) { Held::Lent } else { *h }
            })
            .collect();
        }
        self.enter(sc);
        let item = second.unwrap_or(first);
        if kinds == DICT {
            self.given(first, &format!("(V){{.w = T_STR, .o = &{entry}.k->h}}"));
            if second.is_some() {
                self.given_at(item, &format!("{entry}.v"));
            }
        } else {
            if second.is_some() {
                self.decl_int(first.slot, &format!("ri[{k}]"));
            }
            self.given_at(item, &match form {
                Some(form) => {
                    let (tag, field) = known::parts(form);
                    format!("(V){{.w = {tag}, .{field} = (({} *){p})[ri[{k}]]}}", known::c_type(form))
                }
                None => format!("{p}[ri[{k}]]"),
            });
        }
        self.loop_body(body, brk, cont);
        self.put_label(cont);
        self.line(format!("ri[{k}]++;"));
        self.line(format!("goto {top};"));
        self.put_label(brk);
        if !stays {
            self.line(format!("v2_rel{}(&t[{sp}]);", self.typed.held(e).end().unwrap_or_default()));
        }
        self.f.sp = sp;
        true
    }

    /// The loop's name `n` gets what is at the C place `from`.
    fn given_at(&mut self, n: &Name, from: &str) {
        self.sure_kinds(self.typed.name_kinds(n), infer::ALL, n.span, from);
        self.given(n, from);
    }

    /// The loop's name `n` gets the C value `from`.
    fn given(&mut self, n: &Name, from: &str) {
        if self.is_lent(n.slot) {
            return self.lend(n.slot, from);
        }
        match self.place(0, n.slot) {
            At::Number { kind, .. } => self.decl_number(n.slot, &format!("{from}.{}", known::parts(kind).1)),
            at => {
                let to = at.lvalue(n.slot);
                self.line(format!("v2_put(&{to}, {from}); v2_inc({to});"));
                self.has_value(0, n.slot);
            }
        }
    }

    /// Whether the argument `x` can be lent to the call it is of, as it stays where it is until that is over.
    pub(super) fn lent_item(&self, x: &Expr) -> bool {
        matches!(x.kind, ExprKind::Index { .. } | ExprKind::Member { .. }) && self.typed.kinds(x) & !PLAIN != 0 && self.rooted(x) && self.typed.still_there(x)
    }

    /// Where such an argument is, a C `V *`; `after`: the C that comes after the call, until when debug builds have a copy
    /// in `t[copy]`.
    pub(super) fn lend_item(&mut self, x: &'a Expr, copy: usize, after: &mut String) -> String {
        let sp = self.f.sp;
        let (p, held) = self.item(x);
        self.let_go_of(held);
        self.f.sp = sp;
        if cfg!(debug_assertions) {
            self.line(format!("v2_copy({p}, &t[{copy}]);"));
            let _ = write!(after, "v2_lent(&t[{copy}], {p}); v2_rel_lent(&t[{copy}]); ");
        }
        p
    }
}
