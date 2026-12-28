//! What gives each variable of a file its values, for the hint that says where a null came from
//! (INTERNALS 5.3). Made from the file's text once an error or `v2 build` asks (`SourceMap::setters`).

use std::collections::HashMap;
use std::rc::Rc;

use super::ast::*;
use super::check::declarations;
use super::span::Span;

#[derive(Default)]
pub struct Setters(HashMap<Rc<str>, Vec<Setter>>);

/// A place that gives a name a value.
struct Setter {
    at: u32,
    /// For a declaration, where the code that sees it starts and ends; `None` for an assignment.
    seen: Option<(u32, u32)>,
    value: Value,
    /// Which of the name's setters declares the variable.
    variable: Option<usize>,
}

/// Which of a name's setters declares the variable that the code at `at` sees: the innermost one
/// (`let x = f(x)` reads the one outside).
fn variable(all: &[Setter], at: u32) -> Option<usize> {
    let sees = |s: &Setter| s.seen.is_some_and(|(lo, hi)| lo <= at && at < hi) && !matches!(s.value, Value::Of(v) if v.lo <= at && at < v.hi);
    (0..all.len()).filter(|&i| sees(&all[i])).max_by_key(|&i| all[i].seen)
}

enum Value {
    /// A parameter's, a loop variable's, an import's.
    Any,
    /// Never null: a number, a list, an operator's result.
    Something,
    Of(Span),
}

impl Value {
    fn of(e: &Expr) -> Value {
        use ExprKind::*;
        match &e.kind {
            Bool(_) | Int(_) | Float(_) | Str(_) | FStr(_) | Bytes(_) | List(_) | Dict(_) | Func(_) | Unary(..) | Binary(..) => Value::Something,
            _ => Value::Of(e.span),
        }
    }
}

impl Setters {
    pub fn new(program: &[Stmt]) -> Setters {
        let mut s = Setters::default();
        s.body(program, (0, u32::MAX));
        for all in s.0.values_mut() {
            for i in 0..all.len() {
                all[i].variable = if all[i].seen.is_some() { Some(i) } else { variable(all, all[i].at) };
            }
        }
        s
    }

    /// The values that the variable `name` can have for the code at `at`, without those that are never
    /// null; `None` for one that others give its value: a parameter, a loop's variable, an import.
    pub fn values(&self, name: &str, at: u32) -> Option<Vec<Span>> {
        let all = self.0.get(name)?;
        let read = variable(all, at)?;
        let mut values = Vec::new();
        for s in all.iter().filter(|s| s.variable == Some(read)) {
            match s.value {
                Value::Any => return None,
                Value::Something => {}
                Value::Of(v) => values.push(v),
            }
        }
        Some(values)
    }

    fn add(&mut self, name: &Name, seen: Option<(u32, u32)>, value: Value) {
        self.0.entry(name.text.clone()).or_default().push(Setter { at: name.span.lo, seen, value, variable: None });
    }

    /// The statements of a body, whose names the code in `seen` sees.
    fn body(&mut self, list: &[Stmt], seen: (u32, u32)) {
        for s in list {
            match &s.kind {
                StmtKind::Let(n, Some(e)) | StmtKind::Const(n, e) => self.add(n, Some(seen), Value::of(e)),
                StmtKind::Assign { target: Target::Name(n, _), op, value } => self.add(n, None, if op.is_some() { Value::Something } else { Value::of(value) }),
                StmtKind::For { first, second, body: b, .. } => std::iter::once(first).chain(second).for_each(|n| self.add(n, Some((b.span.lo, b.span.hi)), Value::Any)),
                StmtKind::Try { catch: Some((Some(n), b)), .. } => self.add(n, Some((b.span.lo, b.span.hi)), Value::Any),
                _ => declarations(s).into_iter().for_each(|(name, at)| self.add(&Name::new(name, at), Some(seen), Value::Any)),
            }
            if let StmtKind::Func(f) = &s.kind {
                self.func(f);
            }
            s.parts(&mut |p| match p {
                Part::Expr(e) => self.expr(e),
                Part::Body(b) => self.body(&b.stmts, (b.span.lo, b.span.hi)),
            });
        }
    }

    fn func(&mut self, f: &FuncDecl) {
        let span = match &f.body {
            FuncBody::Block(b) => b.span,
            FuncBody::Expr(e) => e.span,
        };
        let seen = (span.lo, span.hi);
        f.params.iter().map(|(n, _)| n).chain(&f.rest).for_each(|n| self.add(n, Some(seen), Value::Any));
        f.params.iter().filter_map(|(_, d)| d.as_ref()).for_each(|d| self.expr(d));
        match &f.body {
            FuncBody::Block(b) => self.body(&b.stmts, seen),
            FuncBody::Expr(e) => self.expr(e),
        }
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Func(f) => self.func(f),
            _ => e.children(|x| self.expr(x)),
        }
    }
}
