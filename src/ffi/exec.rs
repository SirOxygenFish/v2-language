//! The `extern` statement and native calls inside the interpreter (INTERNALS 16.1, 16.7).

use std::rc::Rc;

use super::call::NativeFn;
use crate::engines::session::MAX_XDEPTH;
use crate::runtime::env::{declare, Env};
use crate::runtime::error::{ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::value::{Callable, DictMap, Value};
use crate::syntax::ast::Extern;
use crate::syntax::span::Span;

impl Interp {
    /// `extern "lib" [as ns] { … }` (16.1): the first reach loads the library and finds every
    /// symbol, kept on the statement (a failure keeps nothing, so the next reach tries again);
    /// every reach binds the names as constants, or `ns` as a dict of them in declaration order.
    pub(crate) fn exec_extern(&mut self, x: &Extern, env: &Env) -> Exec<()> {
        for (name, v) in self.extern_values(x)? {
            declare(env, name, v, true);
        }
        Ok(())
    }

    /// What a reach of `extern` binds, by name: each function, or `ns`'s dict of them.
    pub(crate) fn extern_values(&mut self, x: &Extern) -> Exec<Vec<(Rc<str>, Value)>> {
        let natives = match x.natives.get() {
            Some(n) => n.clone(),
            None => {
                let n: Rc<[Rc<NativeFn>]> = self.bind_extern(x)?.into();
                let _ = x.natives.set(n.clone());
                n
            }
        };
        let value = |f: &Rc<NativeFn>| Value::func(Callable::Native(f.clone()));
        Ok(match &x.alias {
            None => natives.iter().map(|f| (f.sig.name.clone(), value(f))).collect(),
            Some(ns) => {
                let mut map = DictMap::new();
                for f in natives.iter() {
                    map.insert(f.sig.name.clone(), value(f));
                }
                vec![(ns.text.clone(), Value::dict(map))]
            }
        })
    }

    /// 16.1 steps 1-3: the library, then every declared symbol in it.
    fn bind_extern(&mut self, x: &Extern) -> Exec<Vec<Rc<NativeFn>>> {
        let script = &self.sm.file(x.lib.span.file).path;
        let dir = script.parent().unwrap_or(script).to_path_buf();
        let lib = match super::lib::load(&x.lib.text, &dir) {
            Ok(lib) => lib,
            Err(e) => {
                let err = ErrorValue::new("LibraryError", e.message);
                if let Some(h) = e.hint {
                    let _ = err.hint.set(h.into());
                }
                return Err(self.raise(Flow::Error(Rc::new(err)), x.lib.span));
            }
        };
        let (header, decls, spans) = if x.preproc.is_empty() {
            (Vec::new(), x.decls.clone(), x.decl_spans.clone())
        } else {
            self.read_headers(x)?
        };
        let mut found = Vec::with_capacity(decls.len() + header.len());
        // A header's function the library doesn't have is left out; the body's own wins (16.11).
        for sig in header {
            if decls.iter().any(|d| d.name == sig.name) {
                continue;
            }
            if let Some(code) = lib.symbol(sig.symbol()) {
                found.push(Rc::new(NativeFn::new(lib, sig, code)));
            }
        }
        let mut missing: Vec<(&str, Span)> = Vec::new();
        for (sig, at) in decls.iter().zip(&spans) {
            match lib.symbol(sig.symbol()) {
                Some(code) => found.push(Rc::new(NativeFn::new(lib, sig.clone(), code))),
                None => missing.push((&sig.name, *at)),
            }
        }
        if let Some((_, at)) = missing.first() {
            let names: Vec<&str> = missing.iter().map(|(n, _)| *n).collect();
            let msg = format!("not found in library '{}' ({}): {}", x.lib.text, lib.shown, names.join(", "));
            return Err(self.raise(Flow::Error(Rc::new(ErrorValue::new("LibraryError", msg))), *at));
        }
        Ok(found)
    }

    /// A body with `#include` lines (16.11): the headers' functions, then the body's own with
    /// their spans, read now that the headers are.
    fn read_headers(&mut self, x: &Extern) -> Exec<(Vec<crate::ffi::types::Sig>, Vec<crate::ffi::types::Sig>, Vec<Span>)> {
        let file = x.body_span.file;
        let base = x.body_span.lo;
        let at = |sm: &crate::syntax::span::SourceMap, lo: usize, hi: usize| sm.span(file, base + lo as u32, base + hi.max(lo + 1) as u32);
        // A built program's headers were read by `v2 build` (23.6).
        let text = if self.carried { crate::build::carried::header(x) } else { self.header_text(x)? };
        match super::cdecl::parse_with_header(&text, &x.body) {
            Ok((header, own)) => {
                let spans = own.iter().map(|(_, lo, hi)| at(&self.sm, *lo, *hi)).collect();
                Ok((header, own.into_iter().map(|(s, _, _)| s).collect(), spans))
            }
            Err(e) => Err(header_error(self, e.message, None, at(&self.sm, e.lo, e.hi))),
        }
    }

    /// What the C preprocessor prints for a body's `#include` lines (16.11).
    pub(crate) fn header_text(&mut self, x: &Extern) -> Exec<String> {
        let first = x.body.find(&*x.preproc[0]).unwrap_or(0);
        let include_at = self.sm.span(x.body_span.file, x.body_span.lo + first as u32, x.body_span.lo + (first + x.preproc[0].len()).max(first + 1) as u32);
        let compiler = match self.registry.resolve_tag("c") {
            Ok(engine) => engine.argv.clone(),
            Err(Flow::Error(e)) => {
                let hint = "install gcc or clang (v2 doctor shows what V2 finds), or write the declarations in the body".to_string();
                return Err(header_error(self, format!("cannot read the headers without a C compiler: {}", e.message), Some(hint), include_at));
            }
            Err(flow) => return Err(flow),
        };
        let script = &self.sm.file(x.body_span.file).path;
        let dir = script.parent().unwrap_or(script).to_path_buf();
        super::header::preprocess(&compiler, &x.preproc, &dir).map_err(|(message, hint)| header_error(self, message, hint, include_at))
    }
}

/// A header that can't be read: a LibraryError at `span`.
fn header_error(it: &Interp, message: String, hint: Option<String>, span: Span) -> Flow {
    let err = ErrorValue::new("LibraryError", message);
    if let Some(h) = hint {
        let _ = err.hint.set(h.into());
    }
    it.raise(Flow::Error(Rc::new(err)), span)
}

impl Interp {

    /// A call of a native function (16.7 steps 2-4): what V2 printed goes out first, and the
    /// call counts as one level of cross-language depth (9.7).
    pub(crate) fn call_native(&mut self, f: &NativeFn, args: &[Value], named: bool, at: Span) -> Exec<Value> {
        // Another library's (or the C runtime's) buffered output goes out before this one runs.
        if super::call::switching_to(f.compiled.as_ref().map(|c| c.flush)) {
            self.out.flush_or_stop();
        }
        self.out.flush_pending();
        if self.xdepth >= MAX_XDEPTH {
            return Err(self.raise(crate::engines::session::depth_error(), at));
        }
        self.xdepth += 1;
        // A compiled library can call V2 back (15.9), and so can any library once it holds a
        // callback (16.9), and a call whose arguments may make one; before that, an `extern`
        // call needs no scope.
        let r = match &f.compiled {
            Some(c) => {
                // Go's threads aren't in a copy, and a call that waits for one would never end (5.15).
                if crate::runtime::parallel::in_copy() && c.tag == "go" {
                    self.xdepth -= 1;
                    let what = format!("call {}(): Go's threads aren't copied", f.sig.name);
                    return Err(self.raise(crate::runtime::parallel::refused(&what), at));
                }
                let _calling = crate::build::Calling::enter(f);
                self.native_call_scope(Some(c.unit), at, || super::call::call_native(f, args, named))
            }
            None if super::callback::any() || f.is_rich() => self.native_call_scope(None, at, || super::call::call_native(f, args, named)),
            None => Ok(super::call::call_native(f, args, named)),
        };
        self.xdepth -= 1;
        // `exit(n)` inside a reverse call: on the way out, as V2's own exit (15.9).
        let r = r?;
        // A signal that cut the call short (a C sleep returns early): the next statement doesn't
        // run (6.5).
        crate::engines::process::stop_if_interrupted();
        if super::call::flush_due() {
            self.out.flush_or_stop();
        }

        // What a callback raised during the call (16.9).
        if let Some(flow) = super::callback::take_pending() {
            return Err(self.raise(flow, at));
        }
        match r {
            Ok(v) => Ok(v),
            Err((flow, Some(line))) => Err(self.slot_raise(f, flow, line, at)),
            Err((flow, None)) => Err(self.raise(flow, at)),
        }
    }

    /// An error a compiled block's code raised (a Rust panic, a C++ exception, 15.4): at its
    /// line in the block (a panic's; else the block's first line), with the frame
    /// `f (main.v2:L, in @rust fast)` above the V2 frames of the call.
    pub(crate) fn slot_raise(&self, f: &NativeFn, flow: crate::runtime::error::Flow, line: u32, at: Span) -> crate::runtime::error::Flow {
        let (crate::runtime::error::Flow::Error(e), Some(c)) = (&flow, &f.compiled) else { return self.raise(flow, at) };
        // Rust's println! panics when stdout's reader went away (V2 ignores SIGPIPE): the run
        // stops quietly with 141, as V2's own print does (6.5).
        if e.foreign_type.as_deref() == Some("panic") && e.message.starts_with("failed printing to stdout") && crate::engines::process::stdout_gone() {
            crate::engines::process::exit_broken_pipe();
        }
        let o = &c.origin;
        // The error's own line, else the line that defines the function (15.4).
        let line = if line >= 1 && line <= o.line_count { line } else { c.def_line };
        let v2_line = if line >= 1 && line <= o.line_count { o.first_line + line - 1 } else { o.first_line };
        let display = self.sm.file(o.file).display.clone();
        let text = self.sm.line_text(o.file, v2_line);
        let col = text.chars().take_while(|c| c.is_whitespace()).count() as u32 + 1;
        if let Some(span) = self.sm.span_at(o.file, v2_line, col) {
            let _ = e.span.set(span);
        }
        let mut trace: Vec<Rc<str>> = vec![format!("{} ({display}:{v2_line}, in {})", f.sig.name, o.desc).into()];
        trace.extend(self.trace_at(at).iter().cloned());
        let _ = e.trace.set(trace.into());
        flow
    }
}
