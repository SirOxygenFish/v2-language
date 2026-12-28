//! What gives each variable of a file its values, for the hint that says where a null came from
//! (INTERNALS 5.3). Made from the file's text once an error or `v2 build` asks (`SourceMap::setters`).

use std::collections::HashMap;
use std::rc::Rc;

use super::ast::*;
use super::check::declarations;
use super::span::Span;

/// The variables of each name, in the order in which their scopes start.
#[derive(Default)]
pub struct Setters(HashMap<Rc<str>, Named>);

#[derive(Default)]
struct Named {
    all: Vec<Variable>,
    /// The innermost one where the walk is.
    open: Option<usize>,
}

struct Variable {
    /// Where the code that sees it starts and ends.
    seen: (u32, u32),
    /// What its `let` sets it to: there the name is still the one outside (`let x = f(x)`).
    first: Option<Span>,
    /// The one of that name around it.
    outer: Option<usize>,
    /// What it was set to, without what is never null; `None` when others give it its values: a
    /// parameter's callers, a loop, an import.
    values: Option<Vec<Span>>,
}

/// Whether `e` can be null: not a number, a list, an operator's result.
fn can_be_null(e: &Expr) -> bool {
    use ExprKind::*;
    !matches!(e.kind, Bool(_) | Int(_) | Float(_) | Str(_) | FStr(_) | Bytes(_) | List(_) | Dict(_) | Func(_) | Unary(..) | Binary(..))
}

impl Setters {
    pub fn new(program: &[Stmt]) -> Setters {
        let mut s = Setters::default();
        s.scope((0, u32::MAX), &[], program, |_| {});
        s
    }

    /// The values that the variable `name` can have for the code at `at`, without those that are never
    /// null; `None` for one that others give its values.
    pub fn values(&self, name: &str, at: u32) -> Option<&[Span]> {
        let all = &self.0.get(name)?.all;
        let mut i = all.partition_point(|v| v.seen.0 <= at).checked_sub(1)?;
        while at >= all[i].seen.1 || all[i].first.is_some_and(|v| v.lo <= at && at < v.hi) {
            i = all[i].outer?;
        }
        all[i].values.as_deref()
    }

    /// The code at `seen` that has `given` (parameters, a loop's variables) and what `list` declares.
    fn scope(&mut self, seen: (u32, u32), given: &[&Name], list: &[Stmt], more: impl FnOnce(&mut Setters)) {
        let mut own: Vec<(Rc<str>, Option<&Expr>)> = given.iter().map(|n| (n.text.clone(), None)).collect();
        for s in list {
            match &s.kind {
                StmtKind::Let(n, Some(e)) | StmtKind::Const(n, e) => own.push((n.text.clone(), Some(e))),
                _ => own.extend(declarations(s).into_iter().map(|(n, _)| (n, None))),
            }
        }
        for (name, value) in &own {
            let named = self.0.entry(name.clone()).or_default();
            let values = value.map(|e| if can_be_null(e) { vec![e.span] } else { Vec::new() });
            named.all.push(Variable { seen, first: value.map(|e| e.span), outer: named.open, values });
            named.open = Some(named.all.len() - 1);
        }
        more(self);
        list.iter().for_each(|s| self.stmt(s));
        for (name, _) in &own {
            if let Some(named) = self.0.get_mut(name) {
                named.open = named.open.and_then(|i| named.all[i].outer);
            }
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Func(f) => self.func(f),
            StmtKind::Assign { target: Target::Name(n, _), op: None, value } if can_be_null(value) => {
                if let Some(named) = self.0.get_mut(&n.text) {
                    if let Some(values) = named.open.and_then(|i| named.all[i].values.as_mut()) {
                        values.push(value.span);
                    }
                }
            }
            _ => {}
        }
        s.parts(&mut |p| match p {
            Part::Expr(e) => self.expr(e),
            Part::Body(b) => {
                let given: Vec<&Name> = match &s.kind {
                    StmtKind::For { first, second, .. } => std::iter::once(first).chain(second).collect(),
                    StmtKind::Try { catch: Some((name, c)), .. } if std::ptr::eq(c, b) => name.iter().collect(),
                    _ => Vec::new(),
                };
                self.scope((b.span.lo, b.span.hi), &given, &b.stmts, |_| {});
            }
        });
    }

    fn func(&mut self, f: &FuncDecl) {
        let given: Vec<&Name> = f.params.iter().map(|(n, _)| n).chain(&f.rest).collect();
        let list = match &f.body {
            FuncBody::Block(b) => &b.stmts[..],
            FuncBody::Expr(_) => &[],
        };
        self.scope((f.span.lo, f.span.hi), &given, list, |s| {
            f.params.iter().filter_map(|(_, d)| d.as_ref()).for_each(|d| s.expr(d));
            if let FuncBody::Expr(e) = &f.body {
                s.expr(e);
            }
        });
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Func(f) => self.func(f),
            _ => e.children(|x| self.expr(x)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parser::parse_str;

    /// The values that `name` can have where `src` has `name /* here */`, as written.
    fn at(src: &str, name: &str) -> Option<Vec<String>> {
        let setters = Setters::new(&parse_str(src).unwrap());
        let here = src.find(&format!("{name} /* here */")).unwrap() as u32;
        setters.values(name, here).map(|v| v.iter().map(|s| src[s.lo as usize..s.hi as usize].to_string()).collect())
    }

    #[test]
    fn which_variable_it_is_and_what_it_was_set_to() {
        let all = |values: &[&str]| Some(values.iter().map(|v| v.to_string()).collect::<Vec<_>>());
        for (src, want) in [
            ("let x = f()\nprint(x /* here */)", all(&["f()"])),
            ("let x = 1\nx = f()\nx = g()\nx += 2\nprint(x /* here */)", all(&["f()", "g()"])),
            ("let x = 1 + f()\nprint(x /* here */)", all(&[])),
            // Set further on, or by a function made inside.
            ("let x = f()\nwhile true {\n    print(x /* here */)\n    x = g()\n}", all(&["f()", "g()"])),
            ("let x = 0\nlet set = () => { x = f() }\nprint(x /* here */)", all(&["f()"])),
            // Another scope's, before and after.
            ("func a() {\n    let x = f()\n    return x\n}\nlet x = g()\nfunc b() {\n    let x = h()\n    x = i()\n}\nprint(x /* here */)", all(&["g()"])),
            ("func a() { return x /* here */ }\nlet x = g()", all(&["g()"])),
            ("let x = f()\nif true {\n    let x = g(x /* here */)\n}", all(&["f()"])),
            ("let x = f()\nif true {\n    let x = 1\n    x = g()\n    print(x /* here */)\n}", all(&["g()"])),
            // A caller's or a loop's.
            ("let x = f()\nfunc a(x) { return x /* here */ }", None),
            ("let x = f()\nfunc a(x, y = x /* here */) { return y }", None),
            ("let x = f()\nfunc a(...x) { return x /* here */ }", None),
            ("let x = f()\nlet a = x => x /* here */", None),
            ("let x = f()\nfor x in xs.map(x => x * 2) { print(x /* here */) }", None),
            ("let x = f()\nfor i, x in xs { print(x /* here */) }", None),
            ("let x = f()\nfor y in xs.map(x => x * 2) { print(x /* here */) }", all(&["f()"])),
            ("let x = f()\ntry { g() } catch x { print(x /* here */) }", None),
            ("let e = f()\ntry { print(e /* here */) } catch e { g() }", all(&["f()"])),
            ("import \"./x.v2\" as x\nprint(x /* here */)", None),
            ("let x\nprint(x /* here */)", None),
            ("print(x /* here */)", None),
        ] {
            assert_eq!(at(src, if src.contains("e /* here") { "e" } else { "x" }), want, "{src}");
        }
    }
}
