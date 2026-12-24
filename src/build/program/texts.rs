//! Texts in C (INTERNALS 23.2). An f-string is made at once, when all its pieces are known. Of what is a text for
//! sure, a character is read and `x += y` is done where they are.

use super::*;
use infer::{INT, STR};

impl<'a> Gen<'a> {
    /// An f-string into `t[r]`: each piece in its turn becomes an int, a text where it is, or the text made of its value.
    pub(super) fn fstring(&mut self, parts: &'a [FPart], r: usize) {
        let (mut held, mut ints) = (Vec::new(), 0);
        let pieces: Vec<String> = parts.iter().enumerate().map(|(k, p)| match p {
            FPart::Lit(text) => format!("{{{}, {}}}", c_string(text.as_bytes()), text.len()),
            FPart::Expr { expr, fixed: None } if self.typed.kinds(expr) == INT => {
                let v = self.num(expr, INT);
                ints += 1;
                format!("{{b[{0}], v2_int_text(b[{0}], {1})}}", ints - 1, self.load(INT, v))
            }
            FPart::Expr { expr, fixed: None } if self.typed.kinds(expr) == STR => {
                let still = parts[k + 1..].iter().all(|p| self.still_piece(p));
                let (v, more) = self.holder(expr, still);
                held.extend(more);
                format!("V2_PIECE({v})")
            }
            FPart::Expr { expr, fixed } => {
                let (v, site) = (self.expr(expr), self.site(expr.span));
                self.check(format!("v2_fstr_text(&t[{v}], {}, {site})", fixed.map_or(-1, |n| n as i32)));
                held.push(v);
                format!("V2_PIECE(&t[{v}])")
            }
        })
        .collect();
        let room = if ints > 0 { format!("char b[{ints}][24]; ") } else { String::new() };
        self.line(format!("{{ {room}const Piece g[] = {{{}}}; V2_LIT(t[{r}], T_STR, v2_join(g, {})); }}", pieces.join(", "), pieces.len()));
        self.let_go_of(held);
    }

    /// `s[i]` of a text into the C place `to`, which holds nothing to let go of: whether `e` is that.
    pub(super) fn char_of(&mut self, e: &'a Expr, to: &str) -> bool {
        let ExprKind::Index { obj, index, bracket } = &e.kind else { return false };
        if (self.typed.kinds(obj), self.typed.kinds(index)) != (STR, INT) {
            return false;
        }
        let sp = self.f.sp;
        self.kept(|s| {
            let (of, held) = s.holder(obj, s.still(index));
            let i = s.num(index, INT);
            let (i, site, fail, o) = (s.load(INT, i), s.site(*bracket), s.fail(), s.object_of(obj, &of));
            s.line(format!("{{ Str *c = v2_char_of((Str *){o}, {i}); if (!c) {{ v2_no_item({of}, {i}, {site}, -1, 0); {fail}; }} V2_LIT({to}, T_STR, c); }}"));
            s.let_go_of(held);
        });
        self.f.sp = sp;
        true
    }

    /// `x += value` of two texts, done where x is: whether it is that.
    pub(super) fn grow_text(&mut self, n: &'a Name, loc: Loc, op: Option<(BinOp, Span)>, value: &'a Expr) -> bool {
        let (Loc::Slot { hops, index }, Some((BinOp::Add, _))) = (loc, op) else { return false };
        if (self.typed.name_kinds(n), self.typed.kinds(value)) != (STR, STR) || !self.typed.settable(n) {
            return false;
        }
        let at = self.place(hops, index);
        // (What x holds is read before the value is worked out.)
        if !(matches!(at, At::Reg(..)) || self.typed.steady(n) || self.still(value)) {
            return false;
        }
        let x = at.lvalue(index);
        let (v, held) = self.holder(value, true);
        let v = self.object_of(value, &v);
        self.line(format!("v2_str_add(&{x}, (Str *){v});"));
        self.let_go_of(held);
        true
    }
}
