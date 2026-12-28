//! Static checks that need the whole tree (INTERNALS 4.5): block labels, the reserved `v2`
//! name, `break`/`continue`/`return` placement, redeclarations, unused expression values and a
//! loop's `let x = x + 1` that hides the `x` outside it.
//! A file that parses gets every check, and all violations are reported in source order.
//! (Checks that the grammar decides locally are parse errors, raised by the parser.)

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::ast::*;
use super::parser::near_keyword;
use super::span::Span;
use super::token::Kw;
use super::Diag;

pub fn check(program: &[Stmt]) -> Vec<Diag> {
    let mut c = Checker { program, names: OnceCell::new(), diags: Vec::new(), labels: HashMap::new(), scopes: Vec::new(), tail: None };
    c.body(program, Ctx { in_loop: false, in_func: false }, &[], Kind::Plain);
    c.diags.sort_by_key(|d| (d.span.file.0, d.span.lo));
    c.diags
}

#[derive(Clone, Copy)]
struct Ctx {
    in_loop: bool,
    in_func: bool,
}

/// What a body belongs to, for the checks that depend on it.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Loop,
    Func,
}

struct Checker<'a> {
    program: &'a [Stmt],
    /// Every name that the program declares, from the first `other_word` on.
    names: OnceCell<HashSet<Rc<str>>>,
    diags: Vec<Diag>,
    /// Block labels seen so far in the file, with where.
    labels: HashMap<Rc<str>, Span>,
    /// The names declared so far in each enclosing body, innermost last.
    scopes: Vec<HashMap<Rc<str>, Span>>,
    /// The start of a function body's last statement, when it is an expression.
    tail: Option<u32>,
}

impl Checker<'_> {
    /// One body: names declared directly in it (seeded with what the body introduces:
    /// parameters, loop variables, the catch name) must be unique (DOCS 3.3).
    fn body(&mut self, stmts: &[Stmt], ctx: Ctx, introduced: &[&Name], kind: Kind) {
        self.scopes.push(HashMap::new());
        for n in introduced {
            self.declare(n.text.clone(), n.span);
        }
        for (i, s) in stmts.iter().enumerate() {
            if kind == Kind::Loop {
                self.hidden_by_let(s);
            }
            for (name, span) in declarations(s) {
                self.declare(name, span);
            }
            let tail = (kind == Kind::Func && i + 1 == stmts.len()).then_some(s.span.lo);
            let outer = std::mem::replace(&mut self.tail, tail);
            self.stmt(s, ctx);
            self.tail = outer;
        }
        self.scopes.pop();
    }

    fn declare(&mut self, name: Rc<str>, span: Span) {
        let declared = self.scopes.last_mut().expect("a body's scope");
        match declared.get(&name) {
            Some(&first) => self
                .diags
                .push(Diag::new(format!("'{name}' is already declared in this block"), span).note("first declared here", first)),
            None => {
                declared.insert(name, span);
            }
        }
    }

    /// `while i < 5 { let i = i + 1 }`: the let makes a new `i` for one turn of the loop, so the
    /// one outside never changes (4.5). A direct statement of a loop's body that declares a name
    /// declared outside the loop, from a value that reads it.
    fn hidden_by_let(&mut self, s: &Stmt) {
        let StmtKind::Let(n, Some(value)) = &s.kind else { return };
        let outer = self.scopes[..self.scopes.len() - 1].iter().rev().find_map(|d| d.get(&n.text).copied());
        if let Some(first) = outer.filter(|_| reads(value, &n.text)) {
            let msg = format!("this let makes a new '{0}' for one turn of the loop, so the '{0}' outside it never changes", n.text);
            self.diags.push(Diag::new(msg, n.span).note("declared here", first).hint(format!("to change that one, leave out let: {} = …", n.text)));
        }
    }

    /// A statement that is only an expression must be a call or an action block (4.5): any other
    /// value is computed and dropped, which is almost always a mistake (`x == 1` meant as
    /// `x = 1`, or a line starting with `-` meant to continue the line before).
    fn unused_value(&mut self, e: &Expr) {
        let last = match &e.kind {
            ExprKind::OptChain(chain) => &chain.kind,
            k => k,
        };
        if matches!(last, ExprKind::Call { .. } | ExprKind::Block(_)) {
            return;
        }
        // What the line was meant to do, by its shape: a misspelled word, a function's last line, a
        // function not called, a variable not changed.
        let op = |op: &BinOp| match op {
            BinOp::Add => Some("+"),
            BinOp::Sub => Some("-"),
            BinOp::Mul => Some("*"),
            BinOp::Div => Some("/"),
            _ => None,
        };
        // (`- 2` is a number.)
        let signed = match &e.kind {
            ExprKind::Unary(..) | ExprKind::Int(..0) => true,
            ExprKind::Float(x) => x.is_sign_negative(),
            _ => false,
        };
        // JavaScript's and C's `--i`.
        let twice = matches!(&e.kind, ExprKind::Unary(UnOp::Neg, a, x) if matches!(&x.kind, ExprKind::Unary(UnOp::Neg, b, _) if a.hi == b.lo));
        let word = self.other_word(e);
        let hint = match &e.kind {
            _ if twice => "V2 has no --: write x -= 1".to_string(),
            _ if signed => "to continue the previous line, end that line with the operator".to_string(),
            _ if word.is_some() => word.unwrap_or_default(),
            ExprKind::Binary(BinOp::Eq, ..) => "did you mean '='?".to_string(),
            _ if self.tail == Some(e.span.lo) => "to give it back from the function, write return in front of it".to_string(),
            ExprKind::Name(n, _) => format!("to call it, write {0}(); to show it, print({0})", n),
            ExprKind::Member { name, .. } => format!("to call it, add the brackets: {}()", name.text),
            ExprKind::Binary(o, _, a, _) if op(o).is_some() && matches!(a.kind, ExprKind::Name(..)) => {
                let ExprKind::Name(n, _) = &a.kind else { unreachable!("matched above") };
                let o = op(o).unwrap_or("+");
                format!("to change {0}, write {0} {o}= … (or {0} = {0} {o} …)", n)
            }
            _ => "keep it with let x = …, print it, or remove the line".to_string(),
        };
        self.diags.push(Diag::new("this expression's value is not used", e.span).hint(hint));
    }

    /// What a line was meant as that starts with a name the program declares nowhere: Python's
    /// `pass` and bare `raise`, `brek` (4.5).
    fn other_word(&self, e: &Expr) -> Option<String> {
        let (word, alone) = match &e.kind {
            ExprKind::Name(n, _) => (n, true),
            _ => (before_value(e)?, false),
        };
        let hint = match &**word {
            "pass" if alone => "V2 has no pass: an empty body is { }".to_string(),
            "raise" | "rethrow" if alone => "V2 throws an error again with throw and the catch's name: catch e { … throw e }".to_string(),
            _ if alone => near_keyword(word, [Kw::Break, Kw::Continue, Kw::Return])?.1,
            _ => near_keyword(word, [Kw::Return])?.1,
        };
        (!self.names.get_or_init(|| declared(self.program)).contains(word)).then_some(hint)
    }

    fn stmt(&mut self, s: &Stmt, ctx: Ctx) {
        match &s.kind {
            StmtKind::Expr(e) => self.unused_value(e),
            StmtKind::Break if !ctx.in_loop => self.diags.push(Diag::new("break outside a loop", s.span)),
            StmtKind::Continue if !ctx.in_loop => self.diags.push(Diag::new("continue outside a loop", s.span)),
            StmtKind::Return(_) if !ctx.in_func => self.diags.push(Diag::new("return outside a function", s.span)),
            StmtKind::Func(f) => self.func(f),
            StmtKind::EngineImport(imp) => {
                if let Selector::V2 { span } = &imp.selector {
                    self.diags.push(Diag::new("the v2 selector is only valid inside a block", *span));
                }
                self.reserved_selector(&imp.selector);
            }
            StmtKind::Block(b) => return self.block(b, ctx),
            _ => {}
        }
        let is_loop = matches!(s.kind, StmtKind::While { .. } | StmtKind::For { .. });
        let (inner, kind) = if is_loop { (Ctx { in_loop: true, ..ctx }, Kind::Loop) } else { (ctx, Kind::Plain) };
        s.parts(&mut |p| match p {
            Part::Expr(e) => self.expr(e, ctx),
            Part::Body(b) => {
                // What the body starts with: a loop's variables, a catch's error.
                let introduced: Vec<&Name> = match &s.kind {
                    StmtKind::For { first, second, .. } => std::iter::once(first).chain(second).collect(),
                    StmtKind::Try { catch: Some((Some(n), c)), .. } if std::ptr::eq(b, c) => vec![n],
                    _ => Vec::new(),
                };
                self.body(&b.stmts, inner, &introduced, kind);
            }
        });
    }

    fn func(&mut self, f: &FuncDecl) {
        let ctx = Ctx { in_loop: false, in_func: true };
        for (_, default) in &f.params {
            if let Some(d) = default {
                self.expr(d, ctx);
            }
        }
        let introduced: Vec<&Name> = f.params.iter().map(|(n, _)| n).chain(&f.rest).collect();
        match &f.body {
            FuncBody::Block(b) => self.body(&b.stmts, ctx, &introduced, Kind::Func),
            FuncBody::Expr(e) => self.expr(e, ctx),
        }
    }

    fn block(&mut self, b: &EngineBlock, ctx: Ctx) {
        if let Some(label) = &b.label {
            if &*label.text == "v2" {
                self.diags.push(Diag::new("'v2' is reserved for this file's V2 functions", label.span));
            } else if let Some(&first) = self.labels.get(&label.text) {
                self.diags.push(
                    Diag::new(format!("duplicate block label '{}'", label.text), label.span).note("first used here", first),
                );
            } else {
                self.labels.insert(label.text.clone(), label.span);
            }
        }
        for (_, e) in &b.args {
            self.expr(e, ctx);
        }
        for imp in &b.directives.imports {
            self.reserved_selector(&imp.selector);
        }
    }

    /// `v2.x` is not a package selector: `v2` is reserved (4.5).
    fn reserved_selector(&mut self, sel: &Selector) {
        let reserved = match sel {
            Selector::Module { lang, .. } if &*lang.text == "v2" => Some(lang.span),
            Selector::Label { label } if &*label.text == "v2" => Some(label.span),
            _ => None,
        };
        if let Some(span) = reserved {
            self.diags.push(Diag::new("'v2' is reserved for this file's V2 functions", span));
        }
    }

    fn expr(&mut self, e: &Expr, ctx: Ctx) {
        match &e.kind {
            ExprKind::Func(f) => self.func(f),
            ExprKind::Block(b) => self.block(b, ctx),
            _ => e.children(|x| self.expr(x, ctx)),
        }
    }
}

/// Whether `e` reads the name `name` (not inside a function it makes, which runs later).
fn reads(e: &Expr, name: &str) -> bool {
    match &e.kind {
        ExprKind::Name(n, _) => &**n == name,
        ExprKind::Block(_) => false,
        _ => e.any_child(|x| reads(x, name)),
    }
}

/// The name that `e` starts with, where `-` or `[` follows it: `retrun -1` and `retrun [x]` parse as
/// a subtraction and an index.
fn before_value(e: &Expr) -> Option<&Rc<str>> {
    let mut first = None;
    e.children(|x| first = first.or((x.span.lo == e.span.lo).then_some(x)));
    match (&e.kind, &first?.kind) {
        (ExprKind::Binary(BinOp::Sub, ..) | ExprKind::Index { .. } | ExprKind::Slice { .. }, ExprKind::Name(n, _)) => Some(n),
        _ => before_value(first?),
    }
}

/// The names that anything in the program declares: a statement, a parameter, a loop or a catch.
fn declared(program: &[Stmt]) -> HashSet<Rc<str>> {
    let names = RefCell::new(HashSet::new());
    let add = |n: &Name| {
        names.borrow_mut().insert(n.text.clone());
    };
    let params = |f: &FuncDecl| f.params.iter().map(|(p, _)| p).chain(&f.rest).for_each(add);
    let mut stmt = |s: &Stmt| {
        names.borrow_mut().extend(declarations(s).into_iter().map(|(n, _)| n));
        match &s.kind {
            StmtKind::For { first, second, .. } => std::iter::once(first).chain(second).for_each(add),
            StmtKind::Try { catch: Some((Some(n), _)), .. } => add(n),
            StmtKind::Func(f) => params(f),
            _ => {}
        }
    };
    let mut expr = |e: &Expr| {
        if let ExprKind::Func(f) = &e.kind {
            params(f)
        }
    };
    walk_stmts(program, &mut stmt, &mut expr);
    names.into_inner()
}

/// The names a statement declares directly in its body (4.5).
pub(crate) fn declarations(s: &Stmt) -> Vec<(Rc<str>, Span)> {
    match &s.kind {
        StmtKind::Let(n, _) | StmtKind::Const(n, _) => vec![(n.text.clone(), n.span)],
        StmtKind::Func(f) => f.name.iter().map(|n| (n.text.clone(), n.span)).collect(),
        StmtKind::Import { alias, .. } => vec![(alias.text.clone(), alias.span)],
        StmtKind::EngineImport(imp) => imp.names(),
        StmtKind::Extern(x) => match &x.alias {
            Some(a) => vec![(a.text.clone(), a.span)],
            None => x.decls.iter().zip(&x.decl_spans).map(|(d, sp)| (d.name.clone(), *sp)).collect(),
        },
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parser::parse_str;

    fn diags(src: &str) -> Vec<String> {
        let prog = parse_str(src).unwrap();
        check(&prog).into_iter().map(|d| d.message).collect()
    }

    #[test]
    fn many_misspelled_words_are_checked_in_one_walk() {
        // 4.5: with a walk for each word, the time grew with the square of the file.
        let prog = parse_str(&"while f(i) {\n    brek\n}\n".repeat(20_000)).unwrap();
        let start = std::time::Instant::now();
        let found = check(&prog);
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
        assert_eq!((found.len(), found[19_999].hint.as_deref()), (20_000, Some("did you mean 'break'?")));
    }

    #[test]
    fn clean_programs_pass() {
        assert!(diags("let x = 1\nif x { let x = 2 }\nfunc f(a) { return a }\nwhile true { break }").is_empty());
        // Inner bodies may shadow; separate functions have separate bodies.
        assert!(diags("func f(x) { if x { let x = 1 } }\nfunc g(x) { return x }").is_empty());
    }

    #[test]
    fn redeclarations() {
        assert_eq!(diags("let a = 1\nlet a = 2"), vec!["'a' is already declared in this block"]);
        assert_eq!(diags("func f(x) { let x = 1 }"), vec!["'x' is already declared in this block"]);
        assert_eq!(diags("for i in xs { let i = 2 }"), vec!["'i' is already declared in this block"]);
        assert_eq!(diags("try { } catch e { let e = 1 }"), vec!["'e' is already declared in this block"]);
        assert_eq!(diags("func f() { }\nconst f = 1"), vec!["'f' is already declared in this block"]);
        assert_eq!(diags("import \"./u.v2\" as u\nimport { mean as u } from py.statistics"), vec!["'u' is already declared in this block"]);
        assert_eq!(diags("extern \"m\" { double cos(double x); }\nlet cos = 1"), vec!["'cos' is already declared in this block"]);
        assert_eq!(diags("let f = a => { let a = 1 }"), vec!["'a' is already declared in this block"]);
        // The two loop variables are both declared in the loop body.
        assert_eq!(diags("for i, i in xs { }"), vec!["'i' is already declared in this block"]);
        let prog = parse_str("for i, i in xs { }").unwrap();
        let d = &check(&prog)[0];
        assert_eq!((d.span.col, d.notes[0].1.col), (8, 5));
    }

    #[test]
    fn a_word_alone_gets_what_it_was_meant_as() {
        // 4.5: only where nothing declares the word; the caret and the message stay.
        let again = "V2 throws an error again with throw and the catch's name: catch e { … throw e }";
        let meant = |word: &str| format!("did you mean '{word}'?");
        for (src, hint) in [
            ("func todo() {\n    pass\n}", "V2 has no pass: an empty body is { }".to_string()),
            ("if x { pass }", "V2 has no pass: an empty body is { }".to_string()),
            ("try { } catch e { raise }", again.to_string()),
            ("try { } catch e { rethrow }", again.to_string()),
            ("while true { brek }", meant("break")),
            ("while true { contiune }", meant("continue")),
            ("func f(x) {\n    retrun\n}", meant("return")),
            ("func f(x) {\n    retrun -1\n}", meant("return")),
            ("func f(x) {\n    retrun [x]\n}", meant("return")),
            ("func f(x) {\n    retrun [x][0] - 1\n}", meant("return")),
            ("while true { Break }", "V2's own words are written in small letters: break".to_string()),
            ("let i = 1\n--i", "V2 has no --: write x -= 1".to_string()),
            // A name the program declares, and a word near none, keep the hints they had.
            ("let brek = 1\nbrek", "to call it, write brek(); to show it, print(brek)".to_string()),
            ("func pass() { }\npass", "to call it, write pass(); to show it, print(pass)".to_string()),
            ("func f(raise) {\n    raise\n}", "to give it back from the function, write return in front of it".to_string()),
            ("let f = brek => {\n    brek\n    return 1\n}", "to call it, write brek(); to show it, print(brek)".to_string()),
            ("for brek in xs { brek }", "to call it, write brek(); to show it, print(brek)".to_string()),
            ("try { } catch brek { brek }", "to call it, write brek(); to show it, print(brek)".to_string()),
            ("total", "to call it, write total(); to show it, print(total)".to_string()),
            ("require", "to call it, write require(); to show it, print(require)".to_string()),
            ("brek + 1", "to change brek, write brek += … (or brek = brek + …)".to_string()),
            ("let i = 1\n-i", "to continue the previous line, end that line with the operator".to_string()),
            ("let i = 1\n- -i", "to continue the previous line, end that line with the operator".to_string()),
        ] {
            let found = check(&parse_str(src).unwrap());
            assert_eq!(found.len(), 1, "{src}");
            assert_eq!((found[0].message.as_str(), found[0].hint.clone()), ("this expression's value is not used", Some(hint)), "{src}");
        }
    }

    #[test]
    fn placement_and_reserved_names() {
        assert_eq!(diags("break\ncontinue\nreturn 1"), vec!["break outside a loop", "continue outside a loop", "return outside a function"]);
        assert_eq!(diags("while true { func f() { break } }"), vec!["break outside a loop"]);
        assert!(diags("func f() { while true { return 1 } }").is_empty());
        assert_eq!(diags("import { log } from v2"), vec!["the v2 selector is only valid inside a block"]);
        assert_eq!(diags("import { x } from v2.thing"), vec!["'v2' is reserved for this file's V2 functions"]);
        assert_eq!(diags("@py v2 { x }"), vec!["'v2' is reserved for this file's V2 functions"]);
        assert!(diags("@py {\n  @import { log } from v2\n}").is_empty());
    }

    #[test]
    fn duplicate_labels_across_languages_all_reported() {
        let ds = diags("@py stats { 1 }\n@js stats { 1 }\nlet a = 1\nlet a = 2\n@c stats { int x; }");
        assert_eq!(ds, vec!["duplicate block label 'stats'", "'a' is already declared in this block", "duplicate block label 'stats'"]);
    }
}
