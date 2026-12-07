//! `CType`, signatures and platform sizes (INTERNALS 16.4).

use std::cell::OnceCell;
use std::rc::Rc;

// Only the 64-bit targets of INTERNALS ch. 1: pointers and size_t are 8 bytes (16.4).
#[cfg(not(target_pointer_width = "64"))]
compile_error!("V2 supports 64-bit targets only");

/// The V2-visible meaning of a C type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CType {
    Void,
    /// C `_Bool` / C++ `bool` / Rust `bool`: 1 byte.
    Bool,
    Int { size: u8, signed: bool },
    F32,
    F64,
    /// `const char*`: a V2 str goes in as a temporary copy; a result is copied, never freed.
    Str,
    /// Compiled exports only: a result copied, then freed by the library (15.4).
    #[allow(dead_code)] // produced by compiled-block signatures (roadmap 2.3)
    OwnedStr,
    /// Any other pointer: a native pointer, typed when `Param.c` / `Sig.ret_c` says what it
    /// points at (16.8).
    Ptr,
    /// A struct by value (`extern` only, 16.8): `Param.c` / `Sig.ret_c` has its layout.
    Struct,
}

#[allow(dead_code)] // read by the FFI call path (roadmap 2.2)
#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub ty: CType,
    pub spelling: Rc<str>,
    pub name: Option<Rc<str>>,
    /// Only for compiled-block string parameters (`std::string`, `&str`, `String`, 15.3).
    pub non_null: bool,
    /// A non-const `char*`, `unsigned char*` (also through `CHAR`, `BYTE`, `LPSTR`): a buffer the
    /// function may write, which a V2 str can't be (16.5's message says what to declare).
    pub char_buffer: bool,
    /// The whole C type (16.8): what a pointer points at, a struct's fields, a callback's
    /// signature.
    pub c: CTy,
    /// A compiled C/C++ export's rich parameter (15.3): its declaration as written, `@` for its
    /// name (`int (*@)(int)`), for the shim's local.
    pub decl: Option<Rc<str>>,
    /// A Rust slice or `Vec` (15.3): V2 passes the pointer and the length, as two words.
    pub slice: bool,
}

/// A function signature read from C declarations.
#[allow(dead_code)] // read by the FFI call path (roadmap 2.2)
#[derive(Clone, Debug, PartialEq)]
pub struct Sig {
    pub name: Rc<str>,
    pub ret: CType,
    pub ret_spelling: Rc<str>,
    pub params: Vec<Param>,
    /// The result's whole C type (16.8).
    pub ret_c: CTy,
    /// The declaration ends in `...` (16.10).
    pub variadic: bool,
    /// The symbol, when a header's `__asm__("name")` gives one other than `name` (16.11).
    pub link: Option<Rc<str>>,
    /// A Rust `Vec<T>` result (15.3): `ret_c` is a pointer to `T`, given with its length.
    pub ret_slice: bool,
}

impl Sig {
    /// The symbol to look up in the library.
    pub fn symbol(&self) -> &str {
        self.link.as_deref().unwrap_or(&self.name)
    }
}

/// The whole C type of a parameter, a result, a field or what a pointer points at (16.8).
#[derive(Clone, Debug, PartialEq)]
pub enum CTy {
    Void,
    Bool,
    /// `plain_char`: `char` as written, neither `signed` nor `unsigned` (a `char*` is text).
    Int { size: u8, signed: bool, plain_char: bool },
    F32,
    F64,
    /// A pointer; `konst` says the pointee is `const` (nothing is copied back through it).
    Ptr { to: Rc<CTy>, konst: bool },
    /// A type V2 doesn't know the inside of (`FILE`, `struct sqlite3`, a union): behind a pointer
    /// only.
    Opaque(Rc<str>),
    Struct(Rc<StructDef>),
    /// A struct field `T name[N]`.
    Array(Rc<CTy>, usize),
    /// A function type: behind a pointer, a callback.
    Func(Rc<FnTy>),
    /// A struct named before its fields are read (`struct node* next` inside `struct node`, a
    /// pointer to a struct defined further down): the struct once its definition is read,
    /// opaque until then (16.8).
    Later(Rc<Later>),
}

/// A struct tag whose definition comes later in the text (16.8). A struct that points at itself
/// makes a cycle of `Rc`s: its types are kept for the run.
pub struct Later {
    pub name: Rc<str>,
    pub def: OnceCell<CTy>,
}

impl PartialEq for Later {
    /// The same tag of the same text: a cycle is never walked.
    fn eq(&self, other: &Later) -> bool {
        std::ptr::eq(self, other)
    }
}

impl std::fmt::Debug for Later {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Later({})", self.name)
    }
}

/// A struct's fields and layout, as C lays it out (16.8).
#[derive(Clone, Debug, PartialEq)]
pub struct StructDef {
    /// `struct tm`, or the typedef's name for an anonymous one.
    pub name: Rc<str>,
    pub fields: Vec<Field>,
    pub size: usize,
    pub align: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub name: Rc<str>,
    pub ty: CTy,
    pub offset: usize,
}

/// A callback's signature (16.9).
#[derive(Debug, PartialEq)]
pub struct FnTy {
    pub ret: CTy,
    pub params: Vec<Param>,
    pub variadic: bool,
}

impl StructDef {
    /// The layout of `fields` in order, each at its alignment, the size rounded up to the
    /// largest (the C rules of every 64-bit target V2 supports); `None` when a field has no
    /// size (void, an opaque type, a function) or the struct is larger than `MAX_SIZE`.
    pub fn new(name: Rc<str>, fields: Vec<(Rc<str>, CTy)>) -> Option<StructDef> {
        let (mut offset, mut align) = (0usize, 1usize);
        let mut out = Vec::with_capacity(fields.len());
        for (name, ty) in fields {
            let (size, a) = ty.size_align()?;
            offset = offset.checked_next_multiple_of(a)?;
            out.push(Field { name, ty, offset });
            offset = offset.checked_add(size)?;
            align = align.max(a);
        }
        let size = offset.checked_next_multiple_of(align).filter(|&s| s <= MAX_SIZE)?;
        Some(StructDef { name, fields: out, size, align })
    }
}

impl CTy {
    /// What a compiled block's `CType` is, for the paths that share `Sig` (15.3).
    pub fn from_ctype(t: CType) -> CTy {
        match t {
            CType::Void => CTy::Void,
            CType::Bool => CTy::Bool,
            CType::Int { size, signed } => CTy::Int { size, signed, plain_char: false },
            CType::F32 => CTy::F32,
            CType::F64 => CTy::F64,
            CType::Str | CType::OwnedStr => CTy::Ptr { to: Rc::new(CTy::Int { size: 1, signed: CHAR_SIGNED, plain_char: true }), konst: true },
            CType::Ptr | CType::Struct => CTy::Ptr { to: Rc::new(CTy::Void), konst: false },
        }
    }

    /// The type itself, or the struct a `Later` names once its definition is read.
    pub fn get(&self) -> &CTy {
        match self {
            CTy::Later(l) => l.def.get().unwrap_or(self),
            t => t,
        }
    }

    /// Size and alignment in bytes; `None` for what has none (void, opaque, a function) and for
    /// an array larger than `MAX_SIZE`.
    pub fn size_align(&self) -> Option<(usize, usize)> {
        Some(match self.get() {
            CTy::Void | CTy::Opaque(_) | CTy::Func(_) | CTy::Later(_) => return None,
            CTy::Bool => (1, 1),
            CTy::Int { size, .. } => (usize::from(*size), usize::from(*size)),
            CTy::F32 => (4, 4),
            CTy::F64 => (8, 8),
            CTy::Ptr { .. } => (8, 8),
            CTy::Struct(s) => (s.size, s.align),
            CTy::Array(t, n) => {
                let (size, align) = t.size_align()?;
                (size.checked_mul(*n).filter(|&s| s <= MAX_SIZE)?, align)
            }
        })
    }

    /// An array whose items have a size but whose whole doesn't fit in `MAX_SIZE`.
    pub fn too_large(&self) -> bool {
        match self.get() {
            CTy::Array(t, _) => self.size_align().is_none() && (t.size_align().is_some() || t.too_large()),
            _ => false,
        }
    }

    /// A `char*` or `const char*`: text when read (16.8).
    pub fn is_text_pointer(&self) -> bool {
        matches!(self, CTy::Ptr { to, .. } if matches!(**to, CTy::Int { plain_char: true, .. }))
    }

    /// The type as C writes it: `int`, `struct tm*`, `sqlite3*`, `int (*)(const int*, const int*)`.
    pub fn spelling(&self) -> String {
        match self {
            CTy::Void => "void".into(),
            CTy::Bool => "bool".into(),
            CTy::Int { size, signed, plain_char } => match (size, signed, plain_char) {
                (1, _, true) => "char".into(),
                (1, true, _) => "signed char".into(),
                (1, false, _) => "unsigned char".into(),
                (2, true, _) => "short".into(),
                (2, false, _) => "unsigned short".into(),
                (4, true, _) => "int".into(),
                (4, false, _) => "unsigned int".into(),
                (_, true, _) => "long long".into(),
                (_, false, _) => "unsigned long long".into(),
            },
            CTy::F32 => "float".into(),
            CTy::F64 => "double".into(),
            CTy::Ptr { to, konst } => match &**to {
                CTy::Func(f) => {
                    let params: Vec<String> = f.params.iter().map(|p| p.c.spelling()).collect();
                    let dots = if f.variadic { ", ..." } else { "" };
                    format!("{} (*)({}{dots})", f.ret.spelling(), if params.is_empty() { "void".into() } else { params.join(", ") })
                }
                t => format!("{}{}*", if *konst { "const " } else { "" }, t.spelling()),
            },
            CTy::Opaque(n) => n.to_string(),
            CTy::Later(l) => l.name.to_string(),
            CTy::Struct(s) => s.name.to_string(),
            CTy::Array(t, n) => format!("{}[{n}]", t.spelling()),
            CTy::Func(f) => format!("{} ()", f.ret.spelling()),
        }
    }
}

/// `long` / `unsigned long`: 4 bytes on Windows (LLP64), 8 on Linux and macOS (LP64).
pub const LONG_SIZE: u8 = if cfg!(windows) { 4 } else { 8 };

/// Plain `char` is unsigned on aarch64 Linux and signed on every other supported target.
pub const CHAR_SIGNED: bool = !(cfg!(target_arch = "aarch64") && cfg!(target_os = "linux"));

/// The largest type V2 lays out: what one allocation can hold.
pub const MAX_SIZE: usize = isize::MAX as usize;

/// Pointer-sized integers (`size_t`, `intptr_t`, …): V2 supports 64-bit targets only.
pub const PTR_SIZE: u8 = 8;
