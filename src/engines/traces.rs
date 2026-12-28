//! Foreign positions to `.v2` positions (INTERNALS 2.3, 2.5, 12.6): the frames of a worker's
//! `err` as `e.trace` entries, and where the error points.

use std::path::Path;
use std::rc::Rc;

use serde_json::{Map, Value as Json};

use super::session::SessionId;
use crate::runtime::interp::Interp;
use crate::syntax::ast::EngineBlock;
use crate::syntax::scan::canonical_tag;
use crate::syntax::span::{FileId, Span};

/// A worker error's frames, innermost first, and its innermost frame that maps into a block:
/// the position there, that block, and whether the frame is the innermost of all (12.6).
pub struct Frames {
    pub frames: Vec<Rc<str>>,
    pub at: Option<(Span, Rc<EngineBlock>, bool)>,
}

/// The 1-based column of a line's first non-blank char from column `from` on (2.3).
fn first_text_col(line: &str, from: u32) -> u32 {
    from + line.chars().skip(from as usize - 1).position(|c| !c.is_whitespace()).unwrap_or(0) as u32
}

impl Interp {
    /// `@py risky`, or `@py block at main.v2:1` without a label (2.5).
    pub(crate) fn block_desc(&self, b: &EngineBlock) -> String {
        match &b.label {
            Some(l) => format!("@{} {}", canonical_tag(&b.tag.text), l.text),
            None => self.block_name(b),
        }
    }

    /// The block of engine `key` whose body covers `line` of a file that has run; when one-line
    /// blocks share the line, the one that runs, whose tag is at `at`, else the first (2.3).
    fn block_at(&self, file: FileId, line: u32, key: &str, at: Option<Span>) -> Option<&Rc<EngineBlock>> {
        let covers = |b: &&Rc<EngineBlock>| {
            let first = b.loc.body_first_line;
            (first..first.saturating_add(b.loc.line_count.max(1))).contains(&line) && self.engine_key(&b.tag.text).as_deref() == Some(key)
        };
        let bodies = &self.files.get(&file)?.bodies;
        bodies.iter().find(|b| at == Some(b.tag.span) && covers(b)).or_else(|| bodies.iter().find(covers))
    }

    /// The frames of `e` (an `err.error`, 9.6) from session `s`: each `trace` entry printed as
    /// 2.5 says, or with no `trace` the lines of `text`. `at`: the V2 call site.
    pub(crate) fn foreign_frames(&self, s: SessionId, e: &Map<String, Json>, at: Option<Span>) -> Frames {
        let tag = self.sessions[s].key.clone();
        let mut out = Frames { frames: Vec::new(), at: None };
        let trace = e.get("trace").and_then(Json::as_array).filter(|t| !t.is_empty());
        let Some(trace) = trace else {
            if let Some(text) = e.get("text").and_then(Json::as_str) {
                out.frames = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(Rc::from).collect();
            }
            return out;
        };
        for f in trace {
            let (Some(file), Some(line)) = (f.get("file").and_then(Json::as_str), f.get("line").and_then(Json::as_u64)) else { continue };
            let line = u32::try_from(line).unwrap_or(u32::MAX);
            let func = f.get("func").and_then(Json::as_str);
            let fcol = f.get("col").and_then(Json::as_u64).and_then(|c| u32::try_from(c).ok()).filter(|&c| c > 0);
            let id = self.sm.id_of(Path::new(file));
            let (loc, mapped) = match id.and_then(|id| self.block_at(id, line, &tag, at).map(|b| (id, b))) {
                Some((id, b)) => {
                    let display = &self.sm.file(id).display;
                    (format!("{display}:{line}, in {}", self.block_desc(b)), Some((id, b)))
                }
                None => {
                    let shown = id.map_or_else(|| crate::syntax::span::shown_path(file), |id| self.sm.file(id).display.to_string());
                    // A TypeScript file runs on the js engine, but is TypeScript (2.5).
                    let lower = file.to_ascii_lowercase();
                    let lang = if &*tag == "js" && [".ts", ".mts", ".cts"].iter().any(|e| lower.ends_with(e)) { "ts" } else { &*tag };
                    (format!("{shown}:{line}, in {lang}"), None)
                }
            };
            // V8 writes an anonymous function's frame as it writes the block's own top level,
            // so the same unnamed place twice in a row is printed once.
            if func.is_none() && out.frames.last().is_some_and(|l| **l == *loc) {
                continue;
            }
            out.frames.push(match func {
                Some(name) => format!("{name} ({loc})").into(),
                None => loc.into(),
            });
            if let (None, Some((id, b))) = (&out.at, mapped) {
                let text = self.sm.line_text(id, line);
                let col = fcol.and_then(|c| b.loc.col(line - b.loc.body_first_line + 1, c));
                // V2's own code comes before the body on its first line, as in `print(@lua { f( })`.
                let from = if line == b.loc.body_first_line { b.loc.body_col.max(1) } else { 1 };
                let span = col.and_then(|c| self.sm.span_at(id, line, c)).or_else(|| self.sm.span_at(id, line, first_text_col(text, from)));
                if let Some(span) = span {
                    out.at = Some((span, b.clone(), out.frames.len() == 1));
                }
            }
        }
        out
    }
}
