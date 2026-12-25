//! Tokens (INTERNALS 3.2).

use std::fmt;
use std::rc::Rc;

use super::span::Span;

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum Tok {
    /// Magnitude of an integer literal; at most 2^63 (only valid under unary minus, 3.4).
    Int(u64),
    Float(f64),
    Str(Rc<str>),
    Bytes(Rc<[u8]>),
    FStr(Vec<FPartTok>),
    Ident(Rc<str>),
    Kw(Kw),
    Op(Op),
    LBrace(BraceKind),
    RBrace,
    /// `@import` / `@export` (3.6).
    DirImport,
    DirExport,
    /// `@py` in a selector, after `from` or `import` (3.6).
    AtTag(Rc<str>),
    /// `@tag [label]`, followed by arg tokens (if any) and a `BlockBody` (3.7).
    BlockHead { tag: Rc<str>, label: Option<(Rc<str>, Span)> },
    BlockBody(Box<RawBody>),
    /// The `{ … }` of `extern "lib" [as name]` (3.9).
    ExternBody(Box<RawBody>),
    Newline,
    Semi,
    Eof,
}

/// A raw block body exactly as written between its delimiters (3.7).
#[derive(Clone, Debug)]
pub struct RawBody {
    pub text: Rc<str>,
    pub text_span: Span,
    /// The `{` or the opening fence.
    pub open: Span,
    /// The `}` or the closing fence line.
    pub close: Span,
    pub delim: Delim,
    /// For each line of `text`: does it start in code (3.8)?
    pub starts_in_code: Vec<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Delim {
    Brace,
    /// A fence of backticks.
    Fence,
}

#[derive(Clone, Debug)]
pub enum FPartTok {
    Lit(Rc<str>),
    Expr { toks: Vec<Token>, fixed: Option<u8>, span: Span },
}

/// A `{` opens a statement body or a dict literal (3.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BraceKind {
    Body,
    Dict,
}

/// An enum whose every name stands for one fixed text.
macro_rules! texts {
    ($ty:ident: $($name:ident $text:literal)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum $ty {
            $($name),*
        }

        impl $ty {
            pub fn from_text(text: &str) -> Option<$ty> {
                Some(match text {
                    $($text => $ty::$name,)*
                    _ => return None,
                })
            }

            pub fn as_str(self) -> &'static str {
                match self {
                    $($ty::$name => $text),*
                }
            }
        }
    };
}

texts! { Kw:
    Let "let" Const "const" Func "func" Return "return" If "if" Elif "elif" Else "else"
    While "while" For "for" In "in" Not "not" Break "break" Continue "continue" Try "try"
    Catch "catch" Finally "finally" Throw "throw" Import "import" As "as" From "from"
    Extern "extern" True "true" False "false" Null "null"
}

texts! { Op:
    StarStar "**" Ellipsis "..." DotDot ".." QDot "?." QQ "??" FatArrow "=>" EqEq "==" Ne "!="
    Le "<=" Ge ">=" AndAnd "&&" OrOr "||" PlusEq "+=" MinusEq "-=" StarEq "*=" SlashEq "/="
    PercentEq "%=" Plus "+" Minus "-" Star "*" Slash "/" Percent "%" Eq "=" Lt "<" Gt ">"
    Bang "!" Question "?" Colon ":" Dot "." Comma "," LParen "(" RParen ")" LBracket "["
    RBracket "]"
}

/// Human-readable token names for "expected …, found …" messages (INTERNALS 2.5).
impl fmt::Display for Tok {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tok::Int(n) => write!(f, "number `{n}`"),
            Tok::Float(x) => write!(f, "number `{x:?}`"),
            Tok::Str(_) => write!(f, "string"),
            Tok::Bytes(_) => write!(f, "bytes literal"),
            Tok::FStr(_) => write!(f, "string with ${{…}}"),
            Tok::Ident(n) => write!(f, "name `{n}`"),
            Tok::Kw(k) => write!(f, "keyword `{}`", k.as_str()),
            Tok::Op(o) => write!(f, "`{}`", o.as_str()),
            Tok::LBrace(_) => write!(f, "`{{`"),
            Tok::RBrace => write!(f, "`}}`"),
            Tok::DirImport => write!(f, "`@import`"),
            Tok::DirExport => write!(f, "`@export`"),
            Tok::AtTag(t) => write!(f, "a selector tag `@{t}`"),
            Tok::BlockHead { tag, label: Some((l, _)) } => write!(f, "block `@{tag} {l}`"),
            Tok::BlockHead { tag, label: None } => write!(f, "block `@{tag}`"),
            Tok::BlockBody(_) => write!(f, "block body"),
            Tok::ExternBody(_) => write!(f, "extern body"),
            Tok::Newline => write!(f, "end of line"),
            Tok::Semi => write!(f, "`;`"),
            Tok::Eof => write!(f, "end of file"),
        }
    }
}
