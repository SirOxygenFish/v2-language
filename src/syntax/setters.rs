//! What gives each variable of a file its values, for the hint that says where a null came from
//! (INTERNALS 5.3). Made from the file's text once an error or `v2 build` asks (`SourceMap::setters`).

use std::cell::OnceCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::ast::*;
use super::check::declarations;
use super::span::Span;

#[derive(Default)]
pub struct Setters {
    /// The variables of each name.
    names: HashMap<Rc<str>, Named>,
    /// The functions, kept as if they were variables of one name.
    funcs: Named,
}

/// The variables of a name, in the order in which their scopes start.
#[derive(Default)]
struct Named {
    all: Vec<Variable>,
    /// The innermost one where the walk is.
    open: Option<usize>,
}

struct Variable {
    /// Where the code that sees it starts and ends.
    seen: (u32, u32),
    /// Where its `let` ends: until that has run, the name is still the one outside. For a function, where it
    /// is made: a `func` statement's at the start of the body it is in.
    from: u32,
    /// The one of that name around it.
    outer: Option<usize>,
    /// What it was set to, without what is never null; `None` when others give it its values: a
    /// parameter's callers, a loop, an import.
    values: Option<Vec<Span>>,
    /// What they say of a null (`Setters::said`), worked out once: two texts at most, as two that differ say nothing.
    said: OnceCell<Vec<Option<String>>>,
}

/// Whether `e` can be null: not a number, a list, an operator's result.
fn can_be_null(e: &Expr) -> bool {
    use ExprKind::*;
    !matches!(e.kind, Bool(_) | Int(_) | Float(_) | Str(_) | FStr(_) | Bytes(_) | List(_) | Dict(_) | Func(_) | Unary(..) | Binary(..))
}

impl Named {
    fn enter(&mut self, seen: (u32, u32), from: u32, values: Option<Vec<Span>>) {
        self.all.push(Variable { seen, from, outer: self.open, values, said: OnceCell::new() });
        self.open = Some(self.all.len() - 1);
    }

    fn leave(&mut self) {
        self.open = self.open.and_then(|i| self.all[i].outer);
    }

    /// The innermost one that the code at `at` sees.
    fn innermost(&self, at: u32) -> Option<usize> {
        let mut i = self.all.partition_point(|v| v.seen.0 <= at).checked_sub(1)?;
        while at >= self.all[i].seen.1 {
            i = self.all[i].outer?;
        }
        Some(i)
    }
}

impl Setters {
    pub fn new(program: &[Stmt]) -> Setters {
        let mut s = Setters::default();
        s.scope((0, u32::MAX), &[], program, |_| {});
        s
    }

    /// What the values that the variable `name` can have for the code at `at` say of a null, each by `say`, where
    /// all say the same.
    pub fn said(&self, name: &str, at: u32, say: impl Fn(Span) -> Option<String>) -> Option<&str> {
        let mut said = self.meant(name, at).into_iter().flat_map(|i| {
            let v = &self.names[name].all[i];
            v.said.get_or_init(|| {
                let mut said = v.values.as_ref().map_or(vec![None], |values| values.iter().map(|v| say(*v)).collect());
                said.dedup();
                said.truncate(2);
                said
            })
        });
        let first = said.next()?;
        first.as_deref().filter(|_| said.all(|s| s == first))
    }

    /// The variables that `name` can be for the code at `at`: before the end of its `let`, it is the one outside, if
    /// there is one. A function made by then may run after the `let` too, so there it can be both.
    fn meant(&self, name: &str, at: u32) -> Vec<usize> {
        let Some(named) = self.names.get(name) else { return Vec::new() };
        let (mut meant, mut next) = (Vec::new(), named.innermost(at));
        while let Some(i) = next {
            let v = &named.all[i];
            let made = self.made(v.seen, at);
            next = v.outer.filter(|_| made.unwrap_or(at) < v.from);
            if made.is_some() || next.is_none() {
                meant.push(i);
            }
        }
        meant
    }

    /// Where the scope at `seen` makes the function that the code at `at` is in; `None` for code of its own.
    fn made(&self, seen: (u32, u32), at: u32) -> Option<u32> {
        let (mut made, mut next) = (None, self.funcs.innermost(at));
        while let Some(f) = next.map(|i| &self.funcs.all[i]).filter(|f| f.seen != seen && seen.0 <= f.seen.0 && f.seen.1 <= seen.1) {
            (made, next) = (Some(f.from), f.outer);
        }
        made
    }

    /// The code at `seen` that has `given` (parameters, a loop's variables) and what `list` declares.
    fn scope(&mut self, seen: (u32, u32), given: &[&Name], list: &[Stmt], more: impl FnOnce(&mut Setters)) {
        let mut own: Vec<(Rc<str>, u32, Option<&Expr>)> = given.iter().map(|n| (n.text.clone(), seen.0, None)).collect();
        for s in list {
            match &s.kind {
                StmtKind::Let(n, Some(e)) | StmtKind::Const(n, e) => own.push((n.text.clone(), e.span.hi, Some(e))),
                StmtKind::Func(f) => own.extend(f.name.iter().map(|n| (n.text.clone(), seen.0, None))),
                _ => own.extend(declarations(s).into_iter().map(|(n, at)| (n, at.hi, None))),
            }
        }
        for (name, from, value) in &own {
            let values = value.map(|e| if can_be_null(e) { vec![e.span] } else { Vec::new() });
            self.names.entry(name.clone()).or_default().enter(seen, *from, values);
        }
        more(self);
        list.iter().for_each(|s| self.stmt(s, seen.0));
        for (name, ..) in &own {
            if let Some(named) = self.names.get_mut(name) {
                named.leave();
            }
        }
    }

    /// A statement of the body that starts at `body`.
    fn stmt(&mut self, s: &Stmt, body: u32) {
        match &s.kind {
            StmtKind::Func(f) => self.func(f, body),
            StmtKind::Assign { target: Target::Name(n, _), op: None, value } if can_be_null(value) => {
                let meant = self.meant(&n.text, n.span.lo);
                if let Some(named) = self.names.get_mut(&n.text) {
                    for i in meant {
                        named.all[i].values.iter_mut().for_each(|v| v.push(value.span));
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

    /// A function made at `from`.
    fn func(&mut self, f: &FuncDecl, from: u32) {
        let given: Vec<&Name> = f.params.iter().map(|(n, _)| n).chain(&f.rest).collect();
        let list = match &f.body {
            FuncBody::Block(b) => &b.stmts[..],
            FuncBody::Expr(_) => &[],
        };
        let seen = (f.span.lo, f.span.hi);
        self.funcs.enter(seen, from, None);
        self.scope(seen, &given, list, |s| {
            f.params.iter().filter_map(|(_, d)| d.as_ref()).for_each(|d| s.expr(d));
            if let FuncBody::Expr(e) = &f.body {
                s.expr(e);
            }
        });
        self.funcs.leave();
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Func(f) => self.func(f, f.span.lo),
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
        let meant = setters.meant(name, src.find(&format!("{name} /* here */")).unwrap() as u32);
        let values: Option<Vec<_>> = meant.iter().map(|i| setters.names[name].all[*i].values.as_ref()).collect();
        values.filter(|v| !v.is_empty()).map(|v| v.into_iter().flatten().map(|s| src[s.lo as usize..s.hi as usize].to_string()).collect())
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

    #[test]
    fn before_its_let_a_name_is_the_variable_outside() {
        for (src, want) in [
            ("let x = f()\nfunc a() {\n    print(x /* here */)\n    let x = g()\n}", Some(&["f()"][..])),
            ("let x = f()\nfor i in 0..2 {\n    print(x /* here */)\n    let x = g()\n}", Some(&["f()"])),
            ("let x = f()\nfunc a() {\n    if b { print(x /* here */) }\n    let x\n    x = g()\n}", Some(&["f()"])),
            ("func a(x) {\n    if b {\n        print(x /* here */)\n        let x = g()\n    }\n}", None),
            // Past two of them.
            ("let x = f()\nif a {\n    if b {\n        print(x /* here */)\n        let x = g()\n    }\n    let x = h()\n}", Some(&["f()"])),
            // A function made by then can run after the `let` too: one before it, in it, or a `func` anywhere in the body.
            ("let x = f()\nif a {\n    let b = () => x /* here */\n    let x = g()\n}", Some(&["g()", "f()"])),
            ("let x = f()\nif a {\n    let x = g(() => x /* here */)\n}", Some(&["g(() => x /* here */)", "f()"])),
            ("let x = f()\nif a {\n    let x = g()\n    func b() { return () => x /* here */ }\n}", Some(&["g()", "f()"])),
            ("let x = f()\nif a {\n    let x = g()\n    let b = () => x /* here */\n}", Some(&["g()"])),
            ("let x = f()\nif a {\n    let x = g()\n    if b {\n        func c() { return x /* here */ }\n    }\n}", Some(&["g()"])),
            // A `func` is there from the start of the body.
            ("let x = f()\nif a {\n    x = g()\n    print(x /* here */)\n    func x() { }\n}", None),
            // What is set there is that variable too.
            ("let x = 0\nif a {\n    x = f()\n    let x = g()\n}\nprint(x /* here */)", Some(&["f()"])),
            ("let x = 0\nif a {\n    x = f()\n    let x = g()\n    print(x /* here */)\n}", Some(&["g()"])),
            ("let x = 0\nif a {\n    let set = () => { x = f() }\n    let x = g()\n    print(x /* here */)\n}", Some(&["g()", "f()"])),
        ] {
            assert_eq!(at(src, "x"), want.map(|w| w.iter().map(|v| v.to_string()).collect()), "{src}");
        }
    }

    #[test]
    fn what_all_its_values_say() {
        // What `x` says at each of its places in `src`, where a call says its name, and how many values were asked.
        let said = |src: &str| {
            let (setters, asked) = (Setters::new(&parse_str(src).unwrap()), std::cell::Cell::new(0));
            let say = |v: Span| {
                asked.set(asked.get() + 1);
                src[v.lo as usize..v.hi as usize].strip_suffix("()").map(str::to_string)
            };
            let all: Vec<_> = src.match_indices("x /* here */").map(|(i, _)| setters.said("x", i as u32, say).map(str::to_string)).collect();
            (all, asked.get())
        };
        let some = |text: &str| Some(text.to_string());
        // Each value is asked once, however often the variable is used.
        assert_eq!(said("let x = f()\nx = f()\nprint(x /* here */)\nprint(x /* here */)\nprint(x /* here */)"), (vec![some("f"); 3], 2));
        assert_eq!(said("let x = f()\nx = g()\nprint(x /* here */)\nprint(x /* here */)"), (vec![None; 2], 2));
        assert_eq!(said("let x = 1\nx = f()\nx = y.z\nprint(x /* here */)").0, [None]);
        assert_eq!(said("func a(x) { return x /* here */ }").0, [None]);
        // Of two variables: where they say the same, or one is never null.
        assert_eq!(said("let x = f()\nif a {\n    let b = () => x /* here */\n    let x = f()\n}").0, [some("f")]);
        assert_eq!(said("let x = f()\nif a {\n    let b = () => x /* here */\n    let x = g()\n}").0, [None]);
        assert_eq!(said("let x = f()\nif a {\n    let b = () => x /* here */\n    let x = 1\n}").0, [some("f")]);
    }
}
