//! hcc — the in-OS HolyC compiler.
//!
//! This module is included by the kernel (`src/hcapps.rs`) and compiles HolyC
//! source inside TempleRust itself. It emits a flat HC01 x86-64 blob:
//!
//! ```text
//! +0  u32 magic 0x31304348 ("HC01")
//! +4  u32 entry_offset   (blob offset of Main, or the first function)
//! +8  u32 total_len
//! +12 u32 data_offset    (zero-init globals, string literals)
//! +16 .. then code bytes .. then data bytes
//! ```
//!
//! Code is generated for its final load address (LOAD_BASE 0x200000, the
//! kernel loader's PROG_BASE). Calls are `CALL rel32` — to fixed `.hcapi`
//! kernel addresses for `Print`, `Snd`, `Sleep`, ... and rel32 app-to-app.
//!
//! Data model: everything is a signed-agnostic 64-bit integer in `rax`.
//! Binary ops go through push/pop; a compiler-tracked outstanding-push
//! counter makes stack alignment deterministic: one `sub rsp,8` when odd.
//! Locals live at fixed RBP offsets and are zeroed by the prologue.

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::BTreeMap as HashMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

#[derive(Debug)]
pub struct CompileError {
    pub msg: String,
    pub line: u32,
}

impl CompileError {
    fn new(msg: impl Into<String>, line: u32) -> Self {
        Self { msg: msg.into(), line }
    }
}

pub type CResult<T> = Result<T, CompileError>;

macro_rules! bail {
    ($line:expr, $($arg:tt)*) => {
        return Err(CompileError::new(format!($($arg)*), $line))
    };
}

/// Compile HolyC source into a flat HC01 blob. `loader(include, from_file)`
/// resolves `#include` files (VFS in the OS, filesystem in host tests), and
/// `api` maps kernel API symbol names (`HC_Print`, ...) to fixed addresses.
pub fn compile(
    source: &[u8],
    filename: &str,
    loader: &mut dyn FnMut(&str, &str) -> Option<String>,
    api: &HashMap<String, u64>,
) -> CResult<Vec<u8>> {
    let src = core::str::from_utf8(source)
        .map_err(|_| CompileError::new("source is not valid UTF-8", 1))?;
    let expanded = preprocess(src, filename, loader)?;
    let (types, globals, fns, strings) = parse(&expanded, filename)?;
    let mut cg = Cg::new(types, fns, globals, strings, api)?;
    for fi in 0..cg.fns.len() {
        cg.emit_fn(fi)?;
    }
    finalize(cg)
}

// ============================================================ preprocessor ==

/// Line-oriented HolyC preprocessor: #include, #define (object-like),
/// #undef, #ifdef/#ifndef/#else/#endif. Directives are recognized at the
/// start of a logical line; string literals and comments are preserved.
fn preprocess(
    src: &str,
    filename: &str,
    loader: &mut dyn FnMut(&str, &str) -> Option<String>,
) -> CResult<String> {
    let mut macros: HashMap<String, String> = HashMap::new();
    preprocess_into(src, filename, loader, &mut macros, 0)
}

fn preprocess_into(
    src: &str,
    filename: &str,
    loader: &mut dyn FnMut(&str, &str) -> Option<String>,
    macros: &mut HashMap<String, String>,
    depth: u32,
) -> CResult<String> {
    if depth > 16 {
        return Err(CompileError::new("#include nesting too deep", 1));
    }
    let mut out = String::new();
    let mut cond: Vec<(bool, bool)> = Vec::new(); // (parent_active, this_branch_active)
    let mut line_no = 0u32;
    let lines: Vec<&str> = src.lines().collect();
    let mut li = 0usize;
    while li < lines.len() {
        let raw_line = lines[li];
        li += 1;
        line_no += 1;
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim_start();
        let active = cond.iter().all(|&(p, a)| p && a);
        if let Some(rest) = trimmed.strip_prefix('#') {
            let rest = rest.trim_start();
            let mut parts = rest.splitn(2, |c: char| c.is_ascii_whitespace());
            let dir = parts.next().unwrap_or("");
            let arg = parts.next().unwrap_or("").trim();
            match dir {
                "include" => {
                    if !active {
                        continue;
                    }
                    let inc = strip_directive_comment(arg.trim());
                    let Some(rel) = inc.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                        return Err(CompileError::new(
                            "#include expects a quoted \"file\"",
                            line_no,
                        ));
                    };
                    let resolved = resolve_include(rel, filename);
                    let Some(text) = loader(&resolved, filename) else {
                        return Err(CompileError::new(
                            format!("cannot include `{rel}`"),
                            line_no,
                        ));
                    };
                    let expanded = preprocess_into(&text, &resolved, loader, macros, depth + 1)?;
                    out.push_str(&expanded);
                    if !expanded.ends_with('\n') {
                        out.push('\n');
                    }
                }
                "define" => {
                    if !active {
                        continue;
                    }
                    let mut dp = arg.splitn(2, |c: char| c.is_ascii_whitespace());
                    let name = dp.next().unwrap_or("");
                    if name.is_empty()
                        || !name.as_bytes()[0].is_ascii_alphabetic()
                            && name.as_bytes()[0] != b'_'
                    {
                        return Err(CompileError::new("#define expects a name", line_no));
                    }
                    let val = strip_directive_comment(dp.next().unwrap_or("").trim()).to_string();
                    macros.insert(name.to_string(), val);
                }
                "undef" => {
                    if active {
                        macros.remove(arg.trim());
                    }
                }
                "ifdef" | "ifndef" => {
                    let name = arg.split_whitespace().next().unwrap_or("");
                    let defined = macros.contains_key(name);
                    let take = if dir == "ifdef" { defined } else { !defined };
                    let parent = active;
                    cond.push((parent, parent && take));
                }
                "if" => {
                    let val = eval_pp_cond(arg, macros);
                    let parent = active;
                    cond.push((parent, parent && val));
                }
                "else" => {
                    let Some(last) = cond.last_mut() else {
                        return Err(CompileError::new("#else without #if", line_no));
                    };
                    last.1 = last.0 && !last.1;
                }
                "endif" => {
                    if cond.pop().is_none() {
                        return Err(CompileError::new("#endif without #if", line_no));
                    }
                }
                "ifaot" | "ifjit" => {
                    let take = dir == "ifaot";
                    let parent = active;
                    cond.push((parent, parent && take));
                }
                "exe" => {
                    // `#exe { ... }` runs HolyC code at compile time in
                    // TempleOS. This AOT compiler cannot execute compiler-time
                    // HolyC, so reject it instead of silently dropping code.
                    if active {
                        return Err(CompileError::new(
                            "#exe compile-time execution is not implemented",
                            line_no,
                        ));
                    }
                }
                "assert" | "help_index" | "help_file" => {
                    // Compile-time directives outside our small in-OS
                    // preprocessor: ignored.
                }
                _ => {
                    if active {
                        return Err(CompileError::new(
                            format!("unknown preprocessor directive `#{dir}`"),
                            line_no,
                        ));
                    }
                }
            }
            out.push('\n');
            continue;
        }
        if active {
            out.push_str(&expand_macros(line, macros, 0));
        }
        out.push('\n');
    }
    if !cond.is_empty() {
        return Err(CompileError::new("unterminated #if block", line_no.max(1)));
    }
    Ok(out)
}

fn resolve_include(rel: &str, from: &str) -> String {
    if rel.starts_with('/') || rel.contains(':') || rel.contains('/') {
        return rel.to_string();
    }
    // Relative to the including file's directory.
    let norm = from.replace('\\', "/");
    if let Some(pos) = norm.rfind('/') {
        let mut s = String::from(&norm[..pos + 1]);
        s.push_str(rel);
        s
    } else {
        rel.to_string()
    }
}

fn strip_directive_comment(s: &str) -> &str {
    let b = s.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' && i + 1 < b.len() {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == b'"' || c == b'\'' {
            quote = Some(c);
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            return s[..i].trim_end();
        }
        i += 1;
    }
    s.trim_end()
}

fn eval_pp_cond(expr: &str, macros: &HashMap<String, String>) -> bool {
    pp_eval_str(expr, macros, 0) != 0
}

fn pp_eval_str(expr: &str, macros: &HashMap<String, String>, depth: u32) -> i64 {
    if depth > 16 {
        return 0;
    }
    let mut p = Pp {
        s: expr.as_bytes(),
        i: 0,
        macros,
        depth,
    };
    p.expr(0)
}

struct Pp<'a> {
    s: &'a [u8],
    i: usize,
    macros: &'a HashMap<String, String>,
    depth: u32,
}

impl<'a> Pp<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> u8 {
        *self.s.get(self.i).unwrap_or(&0)
    }
    fn starts(&self, t: &str) -> bool {
        self.s.get(self.i..self.i + t.len()).map_or(false, |x| x == t.as_bytes())
    }
    fn ident(&mut self) -> (&'a str, String) {
        let st = self.i;
        while self.i < self.s.len() {
            let c = self.s[self.i];
            if c.is_ascii_alphanumeric() || c == b'_' {
                self.i += 1;
            } else {
                break;
            }
        }
        let raw = core::str::from_utf8(&self.s[st..self.i]).unwrap_or("");
        (raw, raw.to_string())
    }
    fn number(&mut self) -> i64 {
        self.ws();
        let st = self.i;
        if self.starts("0x") || self.starts("0X") {
            self.i += 2;
            let ds = self.i;
            while self.i < self.s.len() && self.s[self.i].is_ascii_hexdigit() {
                self.i += 1;
            }
            let txt = core::str::from_utf8(&self.s[ds..self.i]).unwrap_or("0");
            return i64::from_str_radix(txt, 16).unwrap_or(0);
        }
        let neg_digits = st;
        let _ = neg_digits;
        while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
            self.i += 1;
        }
        let txt = core::str::from_utf8(&self.s[st..self.i]).unwrap_or("0");
        txt.parse::<i64>().unwrap_or(0)
    }
    fn primary(&mut self) -> i64 {
        self.ws();
        if self.peek() == b'(' {
            self.i += 1;
            let v = self.expr(0);
            self.ws();
            if self.peek() == b')' {
                self.i += 1;
            }
            return v;
        }
        if self.peek() == b'!' {
            self.i += 1;
            return (self.primary() == 0) as i64;
        }
        if self.peek() == b'~' {
            self.i += 1;
            return !self.primary();
        }
        if self.peek() == b'-' {
            self.i += 1;
            return self.primary().wrapping_neg();
        }
        if self.peek() == b'+' {
            self.i += 1;
            return self.primary();
        }
        if self.peek().is_ascii_digit() {
            return self.number();
        }
        if self.peek().is_ascii_alphabetic() || self.peek() == b'_' {
            let (raw, name) = self.ident();
            if raw == "defined" {
                self.ws();
                let paren = self.peek() == b'(';
                if paren {
                    self.i += 1;
                }
                self.ws();
                let (_, dn) = self.ident();
                self.ws();
                if paren && self.peek() == b')' {
                    self.i += 1;
                }
                return self.macros.contains_key(&dn) as i64;
            }
            if raw == "true" {
                return 1;
            }
            if raw == "false" {
                return 0;
            }
            return match self.macros.get(&name) {
                Some(v) => pp_eval_str(v, self.macros, self.depth + 1),
                None => 0,
            };
        }
        // Unknown token: consume one byte so we cannot loop forever.
        if self.i < self.s.len() {
            self.i += 1;
        }
        0
    }
    fn bin_op(&mut self) -> Option<(&'static str, u8, u8)> {
        self.ws();
        // (spelling, precedence, width)
        const OPS: [(&str, u8); 15] = [
            ("||", 1),
            ("&&", 2),
            ("|", 3),
            ("^", 4),
            ("&", 5),
            ("==", 6),
            ("!=", 6),
            ("<=", 7),
            (">=", 7),
            ("<<", 8),
            (">>", 8),
            ("<", 7),
            (">", 7),
            ("+", 9),
            ("-", 9),
        ];
        // Multi-char first; '*' and '/' and '%' handled here too.
        for &(op, prec) in OPS.iter() {
            if self.starts(op) {
                // Avoid matching single `<` inside `<<` or `<=`.
                if op == "<" && (self.starts("<=") || self.starts("<<")) {
                    continue;
                }
                if op == ">" && (self.starts(">=") || self.starts(">>")) {
                    continue;
                }
                if op == "|" && self.starts("||") {
                    continue;
                }
                if op == "&" && self.starts("&&") {
                    continue;
                }
                return Some((op, prec, op.len() as u8));
            }
        }
        for (op, prec) in [("*", 10u8), ("/", 10), ("%", 10)] {
            if self.starts(op) {
                return Some((op, prec, 1));
            }
        }
        None
    }
    fn expr(&mut self, min_bp: u8) -> i64 {
        let mut lhs = self.primary();
        loop {
            let Some((op, bp, width)) = self.bin_op() else {
                break;
            };
            if bp < min_bp {
                break;
            }
            self.i += width as usize;
            let rhs = self.expr(bp + 1);
            lhs = match op {
                "||" => (lhs != 0 || rhs != 0) as i64,
                "&&" => (lhs != 0 && rhs != 0) as i64,
                "|" => lhs | rhs,
                "^" => lhs ^ rhs,
                "&" => lhs & rhs,
                "==" => (lhs == rhs) as i64,
                "!=" => (lhs != rhs) as i64,
                "<" => (lhs < rhs) as i64,
                "<=" => (lhs <= rhs) as i64,
                ">" => (lhs > rhs) as i64,
                ">=" => (lhs >= rhs) as i64,
                "<<" => lhs.wrapping_shl((rhs & 63) as u32),
                ">>" => lhs.wrapping_shr((rhs & 63) as u32),
                "+" => lhs.wrapping_add(rhs),
                "-" => lhs.wrapping_sub(rhs),
                "*" => lhs.wrapping_mul(rhs),
                "/" => {
                    if rhs == 0 {
                        0
                    } else {
                        lhs / rhs
                    }
                }
                "%" => {
                    if rhs == 0 {
                        0
                    } else {
                        lhs % rhs
                    }
                }
                _ => 0,
            };
        }
        lhs
    }
}

fn expand_macros(line: &str, macros: &HashMap<String, String>, depth: u32) -> String {
    if macros.is_empty() || depth > 8 {
        return line.to_string();
    }
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        // Keep string/char literals and comments untouched.
        if c == b'"' || c == b'\'' {
            let q = c;
            out.push(c as char);
            i += 1;
            while i < b.len() {
                let x = b[i];
                out.push(x as char);
                i += 1;
                if x == b'\\' && i < b.len() {
                    out.push(b[i] as char);
                    i += 1;
                } else if x == q {
                    break;
                }
            }
        } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            out.push_str(&line[i..]);
            break;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let st = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let name = &line[st..i];
            if let Some(val) = macros.get(name) {
                out.push_str(&expand_macros(val, macros, depth + 1));
            } else {
                out.push_str(name);
            }
        } else {
            out.push(c as char);
            i += 1;
        }
    }
    out
}

// ======================================================== main data types ==

/// Handle into `Types`.
type Ty = u32;

// Built-in type IDs are fixed so codegen can refer to them directly.
const T_I0: Ty = 0;
const T_U0: Ty = 1;
const T_I8: Ty = 2;
const T_U8: Ty = 3;
const T_BOOL: Ty = 4;
const T_I16: Ty = 5;
const T_U16: Ty = 6;
const T_I32: Ty = 7;
const T_U32: Ty = 8;
const T_I64: Ty = 9;
const T_U64: Ty = 10;
const T_F64: Ty = 11;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pri {
    Zero,
    I8,
    U8,
    Bool,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    F64,
}

impl Pri {
    fn size(self) -> u64 {
        match self {
            Pri::Zero => 0,
            Pri::I8 | Pri::U8 | Pri::Bool => 1,
            Pri::I16 | Pri::U16 => 2,
            Pri::I32 | Pri::U32 => 4,
            Pri::I64 | Pri::U64 | Pri::F64 => 8,
        }
    }
    fn signed(self) -> bool {
        matches!(self, Pri::I8 | Pri::I16 | Pri::I32 | Pri::I64 | Pri::Bool)
    }
    fn float(self) -> bool {
        matches!(self, Pri::F64)
    }
}

#[derive(Clone, Debug)]
enum TypeKind {
    Pri(Pri),
    Ptr(Ty),
    Array(Ty, u64),
    Class(usize),
    Fun { ret: Ty, params: Vec<Ty>, variadic: bool },
}

#[derive(Clone, Debug)]
struct Member {
    name: String,
    ty: Ty,
    offset: i64,
}

#[derive(Clone, Debug)]
struct ClassDef {
    is_union: bool,
    size: u64,
    align: u64,
    members: Vec<Member>,
    base: Option<Ty>,
    /// Underlying intrinsic type for declarations like `I64i union I64`.
    raw: Option<Ty>,
    complete: bool,
}

struct Types {
    v: Vec<TypeKind>,
    classes: Vec<ClassDef>,
    named: HashMap<String, Ty>,
    ptrs: HashMap<Ty, Ty>,
    arrays: HashMap<(Ty, u64), Ty>,
    /// Sub-int/union class metadata attached to a built-in primitive type.
    attached: HashMap<Ty, usize>,
}

impl Types {
    fn new() -> Self {
        let mut t = Types {
            v: Vec::new(),
            classes: Vec::new(),
            named: HashMap::new(),
            ptrs: HashMap::new(),
            arrays: HashMap::new(),
            attached: HashMap::new(),
        };
        let prims: [(Ty, Pri, &str); 12] = [
            (T_I0, Pri::Zero, "I0"),
            (T_U0, Pri::Zero, "U0"),
            (T_I8, Pri::I8, "I8"),
            (T_U8, Pri::U8, "U8"),
            (T_BOOL, Pri::Bool, "Bool"),
            (T_I16, Pri::I16, "I16"),
            (T_U16, Pri::U16, "U16"),
            (T_I32, Pri::I32, "I32"),
            (T_U32, Pri::U32, "U32"),
            (T_I64, Pri::I64, "I64"),
            (T_U64, Pri::U64, "U64"),
            (T_F64, Pri::F64, "F64"),
        ];
        for (id, pri, name) in prims {
            debug_assert_eq!(id as usize, t.v.len());
            t.v.push(TypeKind::Pri(pri));
            t.named.insert(name.to_string(), id);
            // "I8i", "U64i", ... are the intrinsic form accepted before
            // class/union definitions and as member types.
            if id != T_BOOL && id != T_F64 {
                t.named.insert(format!("{name}i"), id);
            }
        }
        t.named.insert("F64i".to_string(), T_F64);
        t
    }

    fn push(&mut self, k: TypeKind) -> Ty {
        let id = self.v.len() as Ty;
        self.v.push(k);
        id
    }
    fn ptr_to(&mut self, ty: Ty) -> Ty {
        if let Some(&p) = self.ptrs.get(&ty) {
            return p;
        }
        let p = self.push(TypeKind::Ptr(ty));
        self.ptrs.insert(ty, p);
        p
    }
    fn array_of(&mut self, ty: Ty, n: u64) -> Ty {
        if let Some(&a) = self.arrays.get(&(ty, n)) {
            return a;
        }
        let a = self.push(TypeKind::Array(ty, n));
        self.arrays.insert((ty, n), a);
        a
    }
    fn fun_ty(&mut self, ret: Ty, params: Vec<Ty>, variadic: bool) -> Ty {
        self.push(TypeKind::Fun { ret, params, variadic })
    }
    fn class_idx(&self, ty: Ty) -> Option<usize> {
        match self.v.get(ty as usize)? {
            TypeKind::Class(i) => Some(*i),
            _ => None,
        }
    }
    fn fun_sig(&self, ty: Ty) -> Option<(Ty, Vec<Ty>, bool)> {
        match self.v.get(ty as usize)? {
            TypeKind::Fun { ret, params, variadic } => Some((*ret, params.clone(), *variadic)),
            _ => None,
        }
    }
    fn size(&self, ty: Ty) -> u64 {
        match &self.v[ty as usize] {
            TypeKind::Pri(p) => p.size(),
            TypeKind::Ptr(_) => 8,
            TypeKind::Array(e, n) => self.size(*e) * *n,
            TypeKind::Class(i) => self.classes[*i].size,
            TypeKind::Fun { .. } => 8,
        }
    }
    fn is_ptr(&self, ty: Ty) -> bool {
        matches!(self.v[ty as usize], TypeKind::Ptr(_))
    }
    fn is_array(&self, ty: Ty) -> bool {
        matches!(self.v[ty as usize], TypeKind::Array(..))
    }
    fn is_class(&self, ty: Ty) -> bool {
        matches!(self.v[ty as usize], TypeKind::Class(_))
    }
    fn is_float(&self, ty: Ty) -> bool {
        matches!(self.v[ty as usize], TypeKind::Pri(p) if p.float())
    }
    fn is_int(&self, ty: Ty) -> bool {
        match &self.v[ty as usize] {
            TypeKind::Pri(p) => !p.float(),
            TypeKind::Ptr(_) => true,
            _ => false,
        }
    }
    fn is_unsigned(&self, ty: Ty) -> bool {
        match &self.v[ty as usize] {
            TypeKind::Ptr(_) => true,
            TypeKind::Pri(p) => !p.signed() && !p.float() && *p != Pri::Zero,
            TypeKind::Class(i) => {
                let c = &self.classes[*i];
                if let Some(r) = c.raw {
                    self.is_unsigned(r)
                } else {
                    false
                }
            }
            _ => false,
        }
    }
    fn is_signed(&self, ty: Ty) -> bool {
        match &self.v[ty as usize] {
            TypeKind::Pri(p) => p.signed(),
            TypeKind::Class(i) => self.classes[*i].raw.is_some_and(|r| self.is_signed(r)),
            _ => false,
        }
    }
    /// Rvalue type: arrays decay to pointers to their element type.
    fn decay(&mut self, ty: Ty) -> Ty {
        if let TypeKind::Array(e, _) = self.v[ty as usize] {
            self.ptr_to(e)
        } else {
            ty
        }
    }
    fn elem(&self, ty: Ty) -> Option<Ty> {
        match &self.v[ty as usize] {
            TypeKind::Ptr(e) => Some(*e),
            TypeKind::Array(e, _) => Some(*e),
            _ => None,
        }
    }
    fn array_len(&self, ty: Ty) -> Option<u64> {
        match &self.v[ty as usize] {
            TypeKind::Array(_, n) => Some(*n),
            _ => None,
        }
    }
    fn is_aggregate(&self, ty: Ty) -> bool {
        matches!(self.v[ty as usize], TypeKind::Array(..) | TypeKind::Class(_))
    }

    /// Look up a primitive/class by source-level type name.
    fn lookup(&self, name: &str) -> Option<Ty> {
        self.named.get(name).copied()
    }

    fn new_forward_class(&mut self, _name: &str, is_union: bool, raw: Option<Ty>) -> (Ty, usize) {
        let idx = self.classes.len();
        self.classes.push(ClassDef {
            is_union,
            size: 0,
            align: 1,
            members: Vec::new(),
            base: None,
            raw,
            complete: false,
        });
        let ty = self.push(TypeKind::Class(idx));
        (ty, idx)
    }

    fn align_of(&self, ty: Ty) -> u64 {
        match &self.v[ty as usize] {
            TypeKind::Pri(p) => p.size().max(1),
            TypeKind::Ptr(_) | TypeKind::Fun { .. } => 8,
            TypeKind::Array(e, _) => self.align_of(*e),
            TypeKind::Class(i) => self.classes[*i].align.max(1),
        }
    }

    fn attach(&mut self, ty: Ty, idx: usize) {
        self.attached.insert(ty, idx);
    }

    fn base_size_and_lookup(&self, ty: Ty, name: &str) -> Option<(Ty, i64)> {
        let idx = self.class_idx(ty)?;
        let c = &self.classes[idx];
        for m in &c.members {
            if m.name == name {
                return Some((m.ty, m.offset));
            }
        }
        if let Some(b) = c.base {
            return self.base_size_and_lookup(b, name);
        }
        None
    }

    /// Return (member type, byte offset) for `.` member access on `ty`.
    fn member(&mut self, ty: Ty, name: &str) -> Option<(Ty, i64)> {
        if self.class_idx(ty).is_some() {
            if let Some(x) = self.base_size_and_lookup(ty, name) {
                return Some(x);
            }
        }
        if let Some(&idx) = self.attached.get(&ty) {
            // Look in the attached union first.
            let found = {
                let c = &self.classes[idx];
                c.members.iter().find(|m| m.name == name).map(|m| (m.ty, m.offset))
            };
            if let Some(x) = found {
                return Some(x);
            }
        }
        // Built-in sub-int access on integer primitives: q.i16[2], q.u8[5], ...
        let (sz, is_int) = {
            let sz = self.size(ty);
            let is_int = self.is_int(ty);
            (sz, is_int)
        };
        if is_int && (sz == 2 || sz == 4 || sz == 8) {
            let widths: [(u8, Ty, Ty, &str, &str); 4] = [
                (1, T_I8, T_U8, "i8", "u8"),
                (2, T_I16, T_U16, "i16", "u16"),
                (4, T_I32, T_U32, "i32", "u32"),
                (8, T_I64, T_U64, "i64", "u64"),
            ];
            for (w, st, ut, sn, un) in widths {
                if (w as u64) <= sz && w < 8 {
                    let n = sz / w as u64;
                    if name == sn {
                        let at = self.array_of(st, n);
                        return Some((at, 0));
                    }
                    if name == un {
                        let at = self.array_of(ut, n);
                        return Some((at, 0));
                    }
                }
            }
        }
        None
    }

}

impl Types {
    #[allow(dead_code)]
    fn unused_marker() {}
}

// =============================================================== constants ==

const LOAD_BASE: u64 = 0x200_000;
const HDR_MAGIC: u32 = 0x3130_4348;
const HDR_LEN: u64 = 16;

// ==================================================================== lexer ==

#[derive(Clone, Debug)]
enum Tok {
    Idx(String),
    N(u64),
    F(f64),
    Ch(u64),
    EmptyCh,
    S(Vec<u8>),
    P(String),
}

#[derive(Clone, Debug)]
struct T {
    k: Tok,
    ln: u32,
}

struct Lex {
    b: Vec<u8>,
    i: usize,
    ln: u32,
}

impl Lex {
    fn new(src: &[u8]) -> Self {
        Self { b: src.to_vec(), i: 0, ln: 1 }
    }
    fn err(&self, m: impl Into<String>) -> CompileError {
        CompileError::new(m, self.ln)
    }
    fn eof(&self) -> bool {
        self.i >= self.b.len()
    }
    fn peek(&self) -> u8 {
        if self.eof() { 0 } else { self.b[self.i] }
    }
    fn peek2(&self) -> u8 {
        if self.i + 1 >= self.b.len() { 0 } else { self.b[self.i + 1] }
    }
    fn next(&mut self) -> u8 {
        let c = self.peek();
        self.i += 1;
        if c == b'\n' {
            self.ln += 1;
        }
        c
    }
    fn skip_ws(&mut self) -> CResult<()> {
        loop {
            let c = self.peek();
            if c.is_ascii_whitespace() {
                self.next();
            } else if c == b'/' && self.peek2() == b'/' {
                while !self.eof() && self.peek() != b'\n' {
                    self.next();
                }
            } else if c == b'/' && self.peek2() == b'*' {
                self.next();
                self.next();
                loop {
                    if self.eof() {
                        return Err(self.err("unterminated /* comment"));
                    }
                    if self.peek() == b'*' && self.peek2() == b'/' {
                        self.next();
                        self.next();
                        break;
                    }
                    self.next();
                }
            } else {
                break;
            }
        }
        Ok(())
    }
    fn escape(&mut self) -> CResult<u8> {
        let s = self.next();
        Ok(match s {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'0' => 0,
            b'\\' => b'\\',
            b'"' => b'"',
            b'\'' => b'\'',
            b'x' => {
                let mut v: u64 = 0;
                let mut any = false;
                while self.peek().is_ascii_hexdigit() {
                    let d = (self.peek() as char).to_digit(16).unwrap() as u64;
                    v = v * 16 + d;
                    self.next();
                    any = true;
                }
                if !any {
                    return Err(self.err("\\x with no digits"));
                }
                v as u8
            }
            other => other,
        })
    }

    fn run(mut self) -> CResult<Vec<T>> {
        let mut out = Vec::new();
        loop {
            self.skip_ws()?;
            if self.eof() {
                break;
            }
            let ln = self.ln;
            let c = self.peek();
            if c == b'#' {
                return Err(self.err("preprocessor directive survived preprocessing"));
            }
            let k = if c.is_ascii_alphabetic() || c == b'_' {
                let mut s = Vec::new();
                while self.peek().is_ascii_alphanumeric() || self.peek() == b'_' {
                    s.push(self.next());
                }
                Tok::Idx(String::from_utf8_lossy(&s).into_owned())
            } else if c.is_ascii_digit() {
                let start = self.i;
                let mut v: u64 = 0;
                let mut is_float = false;
                if c == b'0' && (self.peek2() == b'x' || self.peek2() == b'X') {
                    self.next();
                    self.next();
                    if !self.peek().is_ascii_hexdigit() {
                        return Err(self.err("hex digits expected after 0x"));
                    }
                    while self.peek().is_ascii_hexdigit() {
                        let d = (self.peek() as char).to_digit(16).unwrap() as u64;
                        v = v.wrapping_mul(16).wrapping_add(d);
                        self.next();
                    }
                    Tok::N(v)
                } else if c == b'0' && (self.peek2() == b'b' || self.peek2() == b'B') {
                    self.next();
                    self.next();
                    if self.peek() != b'0' && self.peek() != b'1' {
                        return Err(self.err("binary digits expected after 0b"));
                    }
                    while self.peek() == b'0' || self.peek() == b'1' {
                        v = v * 2 + (self.next() - b'0') as u64;
                    }
                    Tok::N(v)
                } else {
                    while self.peek().is_ascii_digit() {
                        v = v.wrapping_mul(10).wrapping_add((self.next() - b'0') as u64);
                    }
                    // HolyC float literal: digits '.' digits [e[+-]digits]
                    // (but not the `...` range token).
                    if (self.peek() == b'.' && self.peek2() != b'.')
                        || self.peek() == b'e'
                        || self.peek() == b'E'
                    {
                        is_float = true;
                        if self.peek() == b'.' {
                            self.next();
                            while self.peek().is_ascii_digit() {
                                self.next();
                            }
                        }
                        if self.peek() == b'e' || self.peek() == b'E' {
                            self.next();
                            if self.peek() == b'+' || self.peek() == b'-' {
                                self.next();
                            }
                            if !self.peek().is_ascii_digit() {
                                return Err(self.err("exponent digits expected"));
                            }
                            while self.peek().is_ascii_digit() {
                                self.next();
                            }
                        }
                    }
                    if is_float {
                        let s = core::str::from_utf8(&self.b[start..self.i]).unwrap_or("0");
                        let f = s.parse::<f64>().unwrap_or(0.0);
                        Tok::F(f)
                    } else {
                        Tok::N(v)
                    }
                }
            } else if c == b'"' {
                self.next();
                let mut bs = Vec::new();
                while self.peek() != b'"' {
                    if self.eof() || self.peek() == b'\n' {
                        return Err(self.err("unterminated string"));
                    }
                    if self.peek() == b'\\' {
                        self.next();
                        let e = self.escape()?;
                        bs.push(e);
                    } else {
                        bs.push(self.next());
                    }
                }
                self.next();
                bs.push(0);
                Tok::S(bs)
            } else if c == b'\'' {
                self.next();
                let mut v = 0u64;
                let mut n = 0;
                while self.peek() != b'\'' {
                    if self.eof() || n == 8 {
                        return Err(self.err("bad char literal"));
                    }
                    let ch = self.next();
                    let ch = if ch == b'\\' { self.escape()? } else { ch };
                    v |= (ch as u64) << (8 * n);
                    n += 1;
                }
                self.next();
                if n == 0 {
                    Tok::EmptyCh
                } else {
                    Tok::Ch(v)
                }
            } else {
                let two = [c, self.peek2()];
                let is_two = matches!(&two[..], b"<<" | b">>" | b"==" | b"!=" | b"<=" | b">="
                    | b"&&" | b"||" | b"++" | b"--" | b"+=" | b"-=" | b"*=" | b"/=" | b"%="
                    | b"&=" | b"|=" | b"^=" | b"^^" | b"->");
                let three = self.b.get(self.i..self.i + 3).unwrap_or(b"");
                if matches!(three, b"<<=" | b">>=" | b"...") {
                    let t = String::from_utf8_lossy(three).into_owned();
                    self.i += 3;
                    Tok::P(t)
                } else if is_two {
                    self.next();
                    self.next();
                    Tok::P(String::from_utf8_lossy(two.as_slice()).into_owned())
                } else if c == b'$' {
                if self.peek2() == b'$' {
                    self.next();
                    self.next();
                    Tok::P("$$".into())
                } else {
                    return Err(self.err("single '$' not supported here"));
                }
            } else if b"(){}[];,=+-*/%<>!~&|^:`?.".contains(&c) {
                    self.next();
                    Tok::P((c as char).to_string())
                } else {
                    return Err(self.err(format!("unexpected character {:?}", c as char)));
                }
            };
            out.push(T { k, ln });
        }
        Ok(out)
    }
}

// ======================================================================= AST ==

#[derive(Clone, Debug)]
enum Expr {
    Lit(u64),
    F(f64),
    Str(u32),
    Id(String),
    Call(String, Vec<Expr>),
    CallPtr(Box<Expr>, Vec<Expr>),
    Cast(Ty, Box<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Inv(Box<Expr>),
    Deref(Box<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Member(Box<Expr>, String, bool), // bool = arrow (->)
    Bin(String, Box<Expr>, Box<Expr>),
    Log(bool, Box<Expr>, Box<Expr>),
    Asg(Option<String>, Box<Expr>, Box<Expr>),
    Inc(Box<Expr>, i64),
    Addr(Box<Expr>),
    Chain(Box<Expr>, Vec<(String, Expr)>),
    SizeOfPending { base: String, chain: Vec<String>, stars: u32 },
    OffsetPending(Vec<String>),
    Skip, // omitted argument: f(,3)
}

#[derive(Clone, Debug)]
enum Init {
    Expr(Expr),
    List(Vec<Init>),
    Empty,
}

#[derive(Clone, Debug)]
struct Decl {
    name: String,
    ty: Ty,
    init: Option<Init>,
}

#[derive(Clone, Debug)]
enum St {
    Empty,
    Expr(Expr),
    Decl(Decl),
    If(Expr, Box<St>, Option<Box<St>>),
    While(Expr, Box<St>),
    DoWhile(Box<St>, Expr),
    For(Box<St>, Option<Expr>, Option<Expr>, Box<St>),
    Ret(Option<Expr>),
    Brk,
    Cont,
    Blk(Vec<St>),
    /// switch temp-var, cases (lo, hi, label), default label, sub-switch
    /// front-porch ASTs by group id, body markers/statements.
    Switch(String, Vec<(i64, i64, usize)>, Option<usize>, Vec<Vec<St>>, Vec<St>),
    Case(usize),
    Goto(String),
    Label(String),
    GlobalInit(usize, Init),
    Asm, // recognized, rejected during code generation until implemented
    Try(Box<St>, Box<St>), // try block, catch block
}

#[derive(Clone, Debug)]
struct FnDef {
    name: String,
    ret: Ty,
    line: u32,
    params: Vec<(String, Ty, Option<Expr>)>,
    variadic: bool,
    body: Vec<St>,
}

#[derive(Debug)]
struct Global {
    name: String,
    ty: Ty,
    init: Option<Init>,
    line: u32,
}

// ==================================================================== parser ==

fn parse(src: &str, name: &str) -> CResult<(Types, Vec<Global>, Vec<FnDef>, Vec<Vec<u8>>)> {
    let ts = Lex::new(src.as_bytes()).run()?;
    if ts.is_empty() {
        // Files containing only directives/comments (e.g. a shared constants
        // header) are valid translation units: produce an empty entry point.
        let ty = Types::new();
        let fns = vec![FnDef {
            name: TOP.into(),
            ret: T_I64,
            line: 1,
            params: Vec::new(),
            variadic: false,
            body: Vec::new(),
        }];
        return Ok((ty, Vec::new(), fns, Vec::new()));
    }
    let mut p = P {
        ts,
        i: 0,
        fns: Vec::new(),
        globals: Vec::new(),
        strings: Vec::new(),
        strmap: HashMap::new(),
        ty: Types::new(),
        lastclass: None,
        top: Vec::new(),
        rt_globals: Vec::new(),
        has_code: false,
    };
    p.program(name)?;
    Ok((p.ty, p.globals, p.fns, p.strings))
}

struct P {
    ts: Vec<T>,
    i: usize,
    fns: Vec<FnDef>,
    globals: Vec<Global>,
    strings: Vec<Vec<u8>>,
    strmap: HashMap<Vec<u8>, u32>,
    ty: Types,
    lastclass: Option<Ty>,
    top: Vec<St>,
    rt_globals: Vec<(usize, Init)>,
    has_code: bool,
}

impl P {
    fn peek(&self) -> &T {
        &self.ts[self.i.min(self.ts.len() - 1)]
    }
    fn at_pun(&self, p: &str) -> bool {
        matches!(&self.peek().k, Tok::P(x) if x == p)
    }
    fn at_type(&self) -> bool {
        matches!(&self.peek().k, Tok::Idx(x)
            if (x == "lastclass" && self.lastclass.is_some()) || self.ty.lookup(x).is_some())
    }
    fn eat(&mut self, p: &str) -> bool {
        if self.at_pun(p) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn want(&mut self, p: &str) -> CResult<()> {
        let ln = self.peek().ln;
        if !self.eat(p) {
            bail!(ln, "expected `{p}`");
        }
        Ok(())
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(&self.peek().k, Tok::Idx(s) if s == kw)
    }
    fn pun_at(&self, k: usize, p: &str) -> bool {
        matches!(self.ts.get(self.i + k).map(|t| &t.k), Some(Tok::P(x)) if x == p)
    }
    fn type_at(&self, k: usize) -> bool {
        matches!(self.ts.get(self.i + k).map(|t| &t.k), Some(Tok::Idx(x))
            if (x == "lastclass" && self.lastclass.is_some()) || self.ty.lookup(x).is_some())
    }
    fn skip_modifiers(&mut self) {
        loop {
            let m = match &self.peek().k {
                Tok::Idx(s) => matches!(
                    s.as_str(),
                    "public"
                        | "private"
                        | "protected"
                        | "extern"
                        | "import"
                        | "_extern"
                        | "_import"
                        | "static"
                        | "interrupt"
                        | "haserrcode"
                        | "argpop"
                        | "noargpop"
                        | "noreg"
                        | "reg"
                        | "no_warn"
                ),
                _ => false,
            };
            if !m {
                break;
            }
            self.i += 1;
        }
    }
    fn ident(&mut self) -> CResult<String> {
        let ln = self.peek().ln;
        let s = match &self.peek().k {
            Tok::Idx(s) => s.clone(),
            t => bail!(ln, "expected identifier, found {:?}", t),
        };
        self.i += 1;
        Ok(s)
    }
    fn parse_type_name(&mut self) -> CResult<Ty> {
        let ln = self.peek().ln;
        let s = match &self.peek().k {
            Tok::Idx(s) => s.clone(),
            t => bail!(ln, "expected type, found {:?}", t),
        };
        self.i += 1;
        if s == "lastclass" {
            return self
                .lastclass
                .ok_or_else(|| CompileError::new("`lastclass` used before any class", ln));
        }
        self.ty
            .lookup(&s)
            .ok_or_else(|| CompileError::new(format!("unknown type `{s}`"), ln))
    }
    fn intern(&mut self, bs: Vec<u8>) -> u32 {
        if let Some(&id) = self.strmap.get(&bs) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(bs.clone());
        self.strmap.insert(bs, id);
        id
    }
    fn const_expr(&mut self) -> CResult<u64> {
        let e = self.assign_expr()?;
        const_val(&e).ok_or_else(|| {
            CompileError::new("expected compile-time constant expression", self.peek().ln)
        })
    }

    fn case_value(&mut self) -> CResult<i64> {
        Ok(self.const_expr()? as i64)
    }

    fn parse_init(&mut self) -> CResult<Init> {
        if self.eat("{") {
            let mut items = Vec::new();
            while !self.at_pun("}") && self.i < self.ts.len() {
                if self.eat(",") {
                    items.push(Init::Empty);
                    continue;
                }
                if self.at_pun("}") {
                    break;
                }
                let item = if self.at_pun("{") {
                    self.parse_init()?
                } else {
                    Init::Expr(self.assign_expr()?)
                };
                items.push(item);
                if self.eat(",") {
                    if self.at_pun("}") {
                        break;
                    }
                    continue;
                }
                break;
            }
            self.want("}")?;
            Ok(Init::List(items))
        } else if self.at_pun(",") || self.at_pun(";") || self.at_pun("}") {
            Ok(Init::Empty)
        } else {
            Ok(Init::Expr(self.assign_expr()?))
        }
    }

    /// Parse a variable declarator after a shared base type. Handles pointer
    /// stars, arrays, and C-style function-pointer declarators `T (*f)(...)`.
    fn parse_declarator(&mut self, base: Ty, allow_infer: bool) -> CResult<Decl> {
        let ln = self.peek().ln;
        if self.at_pun("(") && self.pun_at(1, "*") {
            self.i += 1; // (
            let mut stars = 0u32;
            while self.eat("*") {
                stars += 1;
            }
            let name = self.ident()?;
            self.want(")")?;
            let mut ty = if self.at_pun("(") {
                self.i += 1;
                let (_, ptypes, variadic) = self.parse_params_after_open()?;
                let mut ft = self.ty.fun_ty(base, ptypes, variadic);
                for _ in 0..stars.max(1) {
                    ft = self.ty.ptr_to(ft);
                }
                ft
            } else {
                // Grouped pointer declarator, e.g. `I64 (**pp) = &ptr;`.
                let mut pt = base;
                for _ in 0..stars {
                    pt = self.ty.ptr_to(pt);
                }
                pt
            };
            ty = self.finish_array_dims(ty, allow_infer, None)?;
            let init = if self.eat("=") { Some(self.parse_init()?) } else { None };
            let ty = self.resolve_inferred_dim(ty, &init, allow_infer, ln)?;
            return Ok(Decl { name, ty, init });
        }
        let mut ty = base;
        while self.eat("*") {
            ty = self.ty.ptr_to(ty);
        }
        let name = self.ident()?;
        let dims = self.parse_array_dims()?;
        let init = if self.eat("=") { Some(self.parse_init()?) } else { None };
        let ty = if dims.is_empty() {
            ty
        } else {
            self.fold_array_dims(ty, dims, &init, allow_infer, ln)?
        };
        Ok(Decl { name, ty, init })
    }

    fn parse_array_dims(&mut self) -> CResult<Vec<Option<u64>>> {
        let mut dims = Vec::new();
        while self.eat("[") {
            if self.eat("]") {
                dims.push(None);
            } else {
                let n = self.const_expr()?;
                self.want("]")?;
                if n == 0 {
                    bail!(self.peek().ln, "array size must be positive");
                }
                dims.push(Some(n));
            }
        }
        Ok(dims)
    }

    fn finish_array_dims(
        &mut self,
        ty: Ty,
        allow_infer: bool,
        init: Option<&Init>,
    ) -> CResult<Ty> {
        let dims = self.parse_array_dims()?;
        if dims.is_empty() {
            return Ok(ty);
        }
        self.fold_array_dims(ty, dims, &init.cloned(), allow_infer, self.peek().ln)
    }

    fn resolve_inferred_dim(
        &mut self,
        ty: Ty,
        init: &Option<Init>,
        _allow_infer: bool,
        ln: u32,
    ) -> CResult<Ty> {
        if let Some(Init::List(items)) = init {
            if let Some(elem) = self.ty.elem(ty) {
                if let Some(0) = self.ty.array_len(ty) {
                    return Ok(self.ty.array_of(elem, items.len() as u64));
                }
            }
        }
        let _ = ln;
        Ok(ty)
    }

    fn fold_array_dims(
        &mut self,
        base: Ty,
        dims: Vec<Option<u64>>,
        init: &Option<Init>,
        _allow_infer: bool,
        ln: u32,
    ) -> CResult<Ty> {
        let nd = dims.len();
        let mut cur = base;
        for idx in (0..nd).rev() {
            let n = match dims[idx] {
                Some(n) => n,
                None => {
                    if idx != 0 {
                        bail!(ln, "only the outer array dimension can be omitted");
                    }
                    match init {
                        Some(Init::List(items)) => items.len() as u64,
                        Some(Init::Expr(Expr::Str(sid))) => self.strings[*sid as usize].len() as u64,
                        _ => bail!(ln, "cannot infer array size without an initializer"),
                    }
                }
            };
            cur = self.ty.array_of(cur, n);
        }
        Ok(cur)
    }

    fn decl_list(&mut self, base: Ty, allow_infer: bool) -> CResult<Vec<Decl>> {
        let mut out = Vec::new();
        loop {
            out.push(self.parse_declarator(base, allow_infer)?);
            if !self.eat(",") {
                break;
            }
        }
        Ok(out)
    }

    fn add_global_decl(&mut self, d: Decl, ln: u32) {
        let gidx = self.globals.len();
        let (static_init, dynamic) = match d.init {
            Some(init) if init_is_const(&init) => (Some(init), None),
            Some(init) => (None, Some(init)),
            None => (None, None),
        };
        self.globals.push(Global {
            name: d.name,
            ty: d.ty,
            init: static_init,
            line: ln,
        });
        if let Some(init) = dynamic {
            self.rt_globals.push((gidx, init));
        }
    }

    fn skip_braced(&mut self) -> CResult<()> {
        self.want("{")?;
        let mut depth = 1u32;
        while self.i < self.ts.len() && depth > 0 {
            if self.at_pun("{") {
                depth += 1;
            } else if self.at_pun("}") {
                depth -= 1;
            }
            self.i += 1;
        }
        if depth != 0 {
            bail!(self.peek().ln, "unterminated block");
        }
        Ok(())
    }

    /// Parse `(...)` params; current token is just after the opening `(`.
    /// Returns (named params, parameter types, variadic flag) and consumes `)`.
    fn parse_params_after_open(
        &mut self,
    ) -> CResult<(Vec<(String, Ty, Option<Expr>)>, Vec<Ty>, bool)> {
        let mut params: Vec<(String, Ty, Option<Expr>)> = Vec::new();
        let mut ptypes: Vec<Ty> = Vec::new();
        let mut variadic = false;
        if self.eat(")") {
            return Ok((params, ptypes, variadic));
        }
        let mut idx = 0usize;
        loop {
            if self.eat("...") {
                variadic = true;
                self.want(")")?;
                break;
            }
            self.skip_modifiers();
            let base = self.parse_type_name()?;
            let mut ty = base;
            let name: String;
            if self.at_pun("(") && self.pun_at(1, "*") {
                self.i += 1;
                let mut stars = 0u32;
                while self.eat("*") {
                    stars += 1;
                }
                name = if matches!(self.peek().k, Tok::Idx(_)) {
                    self.ident()?
                } else {
                    format!("$p{idx}")
                };
                self.want(")")?;
                self.want("(")?;
                let (_, fptypes, fpvar) = self.parse_params_after_open()?;
                let mut ft = self.ty.fun_ty(ty, fptypes, fpvar);
                for _ in 0..stars.max(1) {
                    ft = self.ty.ptr_to(ft);
                }
                ty = ft;
            } else {
                while self.eat("*") {
                    ty = self.ty.ptr_to(ty);
                }
                // Optional parameter name.
                name = if matches!(self.peek().k, Tok::Idx(_)) {
                    self.ident()?
                } else {
                    format!("$p{idx}")
                };
                let dims = self.parse_array_dims()?;
                if !dims.is_empty() {
                    // Array parameters decay to pointers. Ignore the outer
                    // (leftmost) dimension, keep any inner dimensions.
                    let nd = dims.len();
                    let mut cur = ty;
                    for idx2 in (1..nd).rev() {
                        let n = dims[idx2].ok_or_else(|| {
                            CompileError::new("inner parameter array dimension missing", self.peek().ln)
                        })?;
                        cur = self.ty.array_of(cur, n);
                    }
                    ty = self.ty.ptr_to(cur);
                }
            }
            let dft = if self.eat("=") {
                Some(self.assign_expr()?)
            } else {
                None
            };
            params.push((name, ty, dft));
            ptypes.push(ty);
            idx += 1;
            if self.eat(",") {
                if self.eat(")") {
                    break;
                }
                continue;
            }
            self.want(")")?;
            break;
        }
        Ok((params, ptypes, variadic))
    }

    fn parse_sizeof_type(&mut self) -> CResult<Ty> {
        let mut ty = self.parse_type_name()?;
        while self.eat("*") {
            ty = self.ty.ptr_to(ty);
        }
        let dims = self.parse_array_dims()?;
        for n in dims.into_iter().rev() {
            if let Some(n) = n {
                ty = self.ty.array_of(ty, n);
            }
        }
        Ok(ty)
    }

    /// Parse a postfix cast's parenthesised type: `(...)` current token after `(`.
    fn parse_cast_type(&mut self) -> CResult<Ty> {
        let mut ty = self.parse_type_name()?;
        while self.eat("*") {
            ty = self.ty.ptr_to(ty);
        }
        let dims = self.parse_array_dims()?;
        for n in dims.into_iter().rev() {
            if let Some(n) = n {
                ty = self.ty.array_of(ty, n);
            }
        }
        Ok(ty)
    }

    fn class_def(&mut self, raw: Option<Ty>) -> CResult<()> {
        let ln = self.peek().ln;
        let kw = self.ident()?;
        if !matches!(kw.as_str(), "class" | "union" | "struct") {
            bail!(ln, "expected class/union");
        }
        let is_union = kw == "union";
        let name = if matches!(self.peek().k, Tok::Idx(_)) && !self.at_pun("{") {
            self.ident()?
        } else {
            format!("$anonclass{}", self.i)
        };
        let mut base: Option<Ty> = None;
        if self.eat(":") {
            self.skip_modifiers();
            base = Some(self.parse_type_name()?);
            if let Some(bt) = base {
                if self.ty.is_ptr(bt) {
                    bail!(ln, "base class cannot be a pointer");
                }
            }
        }
        if self.is_kw(";") || self.at_pun(";") {
            self.i += 1;
            if self.ty.lookup(&name).is_none() {
                let (cty, _) = self.ty.new_forward_class(&name, is_union, raw);
                self.ty.named.insert(name, cty);
            }
            return Ok(());
        }
        self.want("{")?;
        let (cty, idx) = if let Some(raw_ty) = raw {
            if let Some(existing) = self.ty.lookup(&name) {
                if existing != raw_ty {
                    bail!(ln, "cannot redefine existing type `{name}` as intrinsic union");
                }
                let (_, idx) = self.ty.new_forward_class(&name, is_union, Some(raw_ty));
                self.ty.attach(raw_ty, idx);
                (raw_ty, idx)
            } else {
                let (cty, idx) = self.ty.new_forward_class(&name, is_union, Some(raw_ty));
                self.ty.named.insert(name.clone(), cty);
                (cty, idx)
            }
        } else if let Some(existing) = self.ty.lookup(&name) {
            if let Some(ci) = self.ty.class_idx(existing) {
                if self.ty.classes[ci].complete {
                    bail!(ln, "redefinition of class `{name}`");
                }
                (existing, ci)
            } else {
                bail!(ln, "type `{name}` already defined");
            }
        } else {
            let (cty, idx) = self.ty.new_forward_class(&name, is_union, None);
            self.ty.named.insert(name.clone(), cty);
            (cty, idx)
        };

        let mut members: Vec<(String, Ty)> = Vec::new();
        while !self.at_pun("}") && self.i < self.ts.len() {
            while self.eat(";") {}
            if self.at_pun("}") {
                break;
            }
            self.skip_modifiers();
            if self.is_kw("class") || self.is_kw("union") || self.is_kw("struct") {
                self.class_def(None)?;
                continue;
            }
            if !self.at_type() {
                let t = self.peek().clone();
                bail!(t.ln, "expected member declaration in class `{name}`, found {:?}", t.k);
            }
            let mb = self.parse_type_name()?;
            loop {
                if self.at_pun("(") && self.pun_at(1, "*") {
                    self.i += 1;
                    let mut stars = 0u32;
                    while self.eat("*") {
                        stars += 1;
                    }
                    let mname = self.ident()?;
                    self.want(")")?;
                    self.want("(")?;
                    let (_, fptypes, fpvar) = self.parse_params_after_open()?;
                    let mut ft = self.ty.fun_ty(mb, fptypes, fpvar);
                    for _ in 0..stars.max(1) {
                        ft = self.ty.ptr_to(ft);
                    }
                    let dims = self.parse_array_dims()?;
                    let mut mt = ft;
                    for n in dims.into_iter().rev() {
                        let n = n.ok_or_else(|| CompileError::new("unsized array member", ln))?;
                        mt = self.ty.array_of(mt, n);
                    }
                    members.push((mname, mt));
                } else {
                    let mut mt = mb;
                    while self.eat("*") {
                        mt = self.ty.ptr_to(mt);
                    }
                    let mname = self.ident()?;
                    if self.at_pun("(") {
                        // Method declaration/definition inside class: parse and
                        // skip its body for now (data layout unaffected).
                        self.i += 1;
                        let _ = self.parse_params_after_open()?;
                        if self.at_pun("{") {
                            self.skip_braced()?;
                            if self.eat(";") {}
                            break;
                        } else {
                            self.eat(";");
                            break;
                        }
                    }
                    let dims = self.parse_array_dims()?;
                    let mut mt = mt;
                    for n in dims.into_iter().rev() {
                        let n = n.ok_or_else(|| CompileError::new("unsized array member", ln))?;
                        mt = self.ty.array_of(mt, n);
                    }
                    members.push((mname, mt));
                }
                if self.eat(",") {
                    continue;
                }
                if self.eat(";") {
                    break;
                }
                if self.at_pun("}") {
                    break;
                }
                bail!(self.peek().ln, "expected `;` after member in class `{name}`");
            }
        }
        self.want("}")?;

        // class layout
        let mut max_align = 1u64;
        if let Some(bt) = base {
            max_align = max_align.max(self.ty.align_of(bt));
        }
        for &(_, mt) in &members {
            max_align = max_align.max(self.ty.align_of(mt));
        }
        let mut out_members = Vec::new();
        let mut max_end = 0u64;
        if is_union {
            for (mname, mt) in members {
                out_members.push(Member { name: mname, ty: mt, offset: 0 });
                max_end = max_end.max(self.ty.size(mt));
            }
        } else {
            let mut offset = match base {
                Some(bt) => {
                    let bs = self.ty.size(bt);
                    (bs + max_align - 1) & !(max_align - 1)
                }
                None => 0,
            };
            for (mname, mt) in members {
                let a = self.ty.align_of(mt);
                offset = (offset + a - 1) & !(a - 1);
                out_members.push(Member { name: mname, ty: mt, offset: offset as i64 });
                offset += self.ty.size(mt);
            }
            max_end = offset;
        }
        let mut size = (max_end + max_align - 1) & !(max_align - 1);
        if let Some(r) = raw {
            size = size.max(self.ty.size(r));
        }
        {
            let c = &mut self.ty.classes[idx];
            c.is_union = is_union;
            c.members = out_members;
            c.base = base;
            c.size = size;
            c.align = max_align;
            c.raw = raw;
            c.complete = true;
        }
        self.lastclass = Some(cty);

        // Optional trailing declarators: `class Foo { ... } f;`
        if self.eat(";") {
            return Ok(());
        }
        if self.at_pun(",") || matches!(self.peek().k, Tok::Idx(_)) {
            let decls = self.decl_list(cty, true)?;
            self.want(";")?;
            for d in decls {
                self.add_global_decl(d, ln);
            }
        } else {
            self.want(";")?;
        }
        Ok(())
    }

    fn program(&mut self, fname: &str) -> CResult<()> {
        while self.i < self.ts.len() {
            while self.eat(";") {}
            if self.i >= self.ts.len() {
                break;
            }
            self.skip_modifiers();
            if self.i >= self.ts.len() {
                break;
            }
            let ln = self.peek().ln;
            if self.is_kw("class") || self.is_kw("union") || self.is_kw("struct") {
                self.class_def(None)?;
                continue;
            }
            if self.at_type() {
                let base = self.parse_type_name()?;
                if self.is_kw("class") || self.is_kw("union") || self.is_kw("struct") {
                    self.class_def(Some(base))?;
                    continue;
                }
                let save = self.i;
                let mut ret = base;
                while self.eat("*") {
                    ret = self.ty.ptr_to(ret);
                }
                if let Tok::Idx(fname_tok) = self.peek().k.clone() {
                    if self.pun_at(1, "(") {
                        if self.ty.size(ret) == 0 && ret == T_U0 && false {
                            // unreachable; U0 pointer is fine
                        }
                        self.i += 1; // name
                        self.i += 1; // (
                        let (params, _ptypes, variadic) = self.parse_params_after_open()?;
                        if self.eat(";") {
                            // prototype: skip
                            continue;
                        }
                        self.want("{")?;
                        let mut body = Vec::new();
                        self.block_body(&mut body, false)?;
                        self.want("}")?;
                        self.fns.push(FnDef {
                            name: fname_tok,
                            ret,
                            line: ln,
                            params,
                            variadic,
                            body,
                        });
                        continue;
                    }
                }
                self.i = save;
                let decls = self.decl_list(base, true)?;
                self.want(";")?;
                for d in decls {
                    self.add_global_decl(d, ln);
                }
                continue;
            }
            let s = self.statement(false)?;
            self.top.push(s);
            self.has_code = true;
        }
        let mut all: Vec<St> = Vec::new();
        for (g, init) in self.rt_globals.drain(..) {
            all.push(St::GlobalInit(g, init));
        }
        all.extend(core::mem::take(&mut self.top));
        let has_main = self
            .fns
            .iter()
            .any(|f| f.name == "Main" || f.name.eq_ignore_ascii_case("main"));
        if !all.is_empty() || (!self.has_code && has_main) {
            if !self.has_code && has_main {
                all.push(St::Ret(Some(Expr::Call("Main".into(), vec![]))));
            }
            self.fns.push(FnDef {
                name: TOP.into(),
                ret: T_I64,
                line: 1,
                params: vec![],
                variadic: false,
                body: all,
            });
        }
        if self.fns.is_empty() {
            bail!(1, "{fname}: nothing to run");
        }
        Ok(())
    }

    fn switch(&mut self, ln: u32) -> CResult<St> {
        self.i += 1;
        let close = if self.eat("[") { "]" } else { self.want("(")?; ")" };
        let value = self.assign_expr()?;
        self.want(close)?;
        self.want("{")?;
        let var = format!("$switch{}", self.i);
        let (mut cases, mut default, mut body) = (Vec::new(), None, Vec::new());
        let (mut next, mut label) = (0i64, 0usize);
        while !self.at_pun("}") {
            if self.is_kw("case") {
                self.i += 1;
                let lo = if self.at_pun(":") { next } else { self.case_value()? };
                let hi = if self.eat("...") { self.case_value()? } else { lo };
                self.want(":")?;
                next = hi.wrapping_add(1);
                cases.push((lo, hi, label));
                body.push(St::Case(label));
                label += 1;
            } else if self.is_kw("default") {
                self.i += 1;
                self.want(":")?;
                default = Some(label);
                body.push(St::Case(label));
                label += 1;
            } else if self.is_kw("start") || self.is_kw("end") {
                self.i += 1;
                self.want(":")?;
            } else if self.i >= self.ts.len() {
                bail!(ln, "unterminated switch");
            } else {
                body.push(self.statement(true)?);
            }
        }
        self.want("}")?;
        let tmp = Decl {
            name: var.clone(),
            ty: T_I64,
            init: Some(Init::Expr(value)),
        };
        Ok(St::Blk(vec![St::Decl(tmp), St::Switch(var, cases, default, Vec::new(), body)]))
    }

    fn stmt_or_block(&mut self, loop_ok: bool) -> CResult<St> {
        if self.at_pun("{") {
            self.i += 1;
            let mut v = Vec::new();
            self.block_body(&mut v, loop_ok)?;
            self.want("}")?;
            return Ok(St::Blk(v));
        }
        self.statement(loop_ok)
    }

    fn block_body(&mut self, v: &mut Vec<St>, loop_ok: bool) -> CResult<()> {
        while !self.at_pun("}") && self.i < self.ts.len() {
            v.push(self.statement(loop_ok)?);
        }
        Ok(())
    }

    fn statement(&mut self, loop_ok: bool) -> CResult<St> {
        let ln = self.peek().ln;
        self.skip_modifiers();
        if self.eat("{") {
            let mut v = Vec::new();
            self.block_body(&mut v, loop_ok)?;
            self.want("}")?;
            return Ok(St::Blk(v));
        }
        if self.is_kw("no_warn") {
            self.i += 1;
            let _ = self.assign_expr()?;
            self.want(";")?;
            return Ok(St::Empty);
        }
        if self.is_kw("asm") {
            self.i += 1;
            self.want("{")?;
            let mut depth = 1u32;
            while self.i < self.ts.len() && depth > 0 {
                if self.at_pun("{") {
                    depth += 1;
                } else if self.at_pun("}") {
                    depth -= 1;
                    if depth == 0 {
                        self.i += 1;
                        break;
                    }
                }
                self.i += 1;
            }
            if depth != 0 {
                bail!(ln, "unterminated asm block");
            }
            self.eat(";");
            return Ok(St::Asm);
        }
        if self.is_kw("try") {
            self.i += 1;
            let t = self.stmt_or_block(loop_ok)?;
            if !self.is_kw("catch") {
                bail!(ln, "expected catch after try");
            }
            self.i += 1;
            let c = self.stmt_or_block(loop_ok)?;
            return Ok(St::Try(Box::new(t), Box::new(c)));
        }
        if self.is_kw("lock") {
            self.i += 1;
            return self.stmt_or_block(loop_ok);
        }
        if self.at_type() {
            let base = self.parse_type_name()?;
            let decls = self.decl_list(base, true)?;
            self.want(";")?;
            if decls.len() == 1 {
                return Ok(St::Decl(decls.into_iter().next().unwrap()));
            }
            return Ok(St::Blk(decls.into_iter().map(St::Decl).collect()));
        }
        if self.eat(";") {
            return Ok(St::Empty);
        }
        if self.is_kw("if") {
            self.i += 1;
            self.want("(")?;
            let c = self.assign_expr()?;
            self.want(")")?;
            let then = Box::new(self.stmt_or_block(loop_ok)?);
            let els = if self.is_kw("else") {
                self.i += 1;
                Some(Box::new(self.stmt_or_block(loop_ok)?))
            } else {
                None
            };
            return Ok(St::If(c, then, els));
        }
        if self.is_kw("while") {
            self.i += 1;
            self.want("(")?;
            let c = self.assign_expr()?;
            self.want(")")?;
            let body = Box::new(self.stmt_or_block(true)?);
            return Ok(St::While(c, body));
        }
        if self.is_kw("do") {
            self.i += 1;
            let body = Box::new(self.stmt_or_block(true)?);
            if !self.is_kw("while") {
                bail!(ln, "expected `while` after do-block");
            }
            self.i += 1;
            self.want("(")?;
            let c = self.assign_expr()?;
            self.want(")")?;
            self.want(";")?;
            return Ok(St::DoWhile(body, c));
        }
        if self.is_kw("for") {
            self.i += 1;
            self.want("(")?;
            let init: St = if self.eat(";") {
                St::Empty
            } else if self.at_type() {
                let base = self.parse_type_name()?;
                let decls = self.decl_list(base, true)?;
                self.want(";")?;
                if decls.len() == 1 {
                    St::Decl(decls.into_iter().next().unwrap())
                } else {
                    St::Blk(decls.into_iter().map(St::Decl).collect())
                }
            } else {
                let e = self.assign_expr()?;
                self.want(";")?;
                St::Expr(e)
            };
            let cond = if self.at_pun(";") { None } else { Some(self.assign_expr()?) };
            self.want(";")?;
            let post = if self.at_pun(")") { None } else { Some(self.assign_expr()?) };
            self.want(")")?;
            let body = Box::new(self.stmt_or_block(true)?);
            return Ok(St::For(Box::new(init), cond, post, body));
        }
        if self.is_kw("switch") {
            return self.switch(ln);
        }
        if self.is_kw("goto") {
            self.i += 1;
            let name = self.ident()?;
            self.want(";")?;
            return Ok(St::Goto(name));
        }
        if matches!(self.peek().k, Tok::Idx(_)) && self.pun_at(1, ":") {
            let name = self.ident()?;
            self.i += 1;
            return Ok(St::Label(name));
        }
        if let Tok::Ch(v) = self.peek().k {
            if v == 0 || self.pun_at(1, ";") {
                self.i += 1;
                let out = if v == 0 {
                    vec![St::Expr(Expr::Call("Putc".into(), vec![self.assign_expr()?]))]
                } else {
                    v.to_le_bytes()
                        .iter()
                        .take_while(|&&c| c != 0)
                        .map(|&c| St::Expr(Expr::Call("Putc".into(), vec![Expr::Lit(c as u64)])))
                        .collect()
                };
                self.want(";")?;
                return Ok(St::Blk(out));
            }
        }
        if let Tok::S(bs) = self.peek().k.clone() {
            self.i += 1;
            let mut args = Vec::new();
            if bs.len() == 1 && !self.at_pun(";") && !self.at_pun(",") {
                args.push(self.assign_expr()?);
            } else {
                args.push(Expr::Str(self.intern(bs)));
            }
            while self.eat(",") {
                args.push(self.assign_expr()?);
            }
            self.want(";")?;
            return Ok(St::Expr(Expr::Call("Print".into(), args)));
        }
        if self.is_kw("return") {
            self.i += 1;
            let e = if self.at_pun(";") { None } else { Some(self.assign_expr()?) };
            self.want(";")?;
            return Ok(St::Ret(e));
        }
        if self.is_kw("break") {
            self.i += 1;
            self.want(";")?;
            return Ok(St::Brk);
        }
        if self.is_kw("continue") {
            self.i += 1;
            self.want(";")?;
            if !loop_ok {
                bail!(ln, "continue outside of a loop");
            }
            return Ok(St::Cont);
        }
        let e = self.assign_expr()?;
        self.want(";")?;
        Ok(St::Expr(e))
    }

    // ---- expressions ----

    fn parse_call_args(&mut self) -> CResult<Vec<Expr>> {
        self.want("(")?;
        let mut args = Vec::new();
        if self.eat(")") {
            return Ok(args);
        }
        loop {
            if self.at_pun(",") {
                args.push(Expr::Skip);
                self.i += 1;
                continue;
            }
            if self.at_pun(")") {
                self.i += 1;
                break;
            }
            args.push(self.assign_expr()?);
            if self.eat(",") {
                if self.at_pun(")") {
                    self.i += 1;
                    break;
                }
                continue;
            }
            self.want(")")?;
            break;
        }
        Ok(args)
    }

    fn postfix(&mut self) -> CResult<Expr> {
        let mut e = self.primary()?;
        loop {
            if self.at_pun("(") {
                if self.type_at(1) {
                    self.i += 1;
                    let ty = self.parse_cast_type()?;
                    self.want(")")?;
                    e = Expr::Cast(ty, Box::new(e));
                } else {
                    let args = self.parse_call_args()?;
                    e = match e {
                        Expr::Id(name) => Expr::Call(name, args),
                        other => Expr::CallPtr(Box::new(other), args),
                    };
                }
            } else if self.at_pun("[") {
                self.i += 1;
                let ix = self.assign_expr()?;
                self.want("]")?;
                e = Expr::Index(Box::new(e), Box::new(ix));
            } else if self.at_pun("++") {
                self.i += 1;
                e = Expr::Inc(Box::new(e), 1);
            } else if self.at_pun("--") {
                self.i += 1;
                e = Expr::Inc(Box::new(e), -1);
            } else if self.at_pun("->") {
                self.i += 1;
                let m = self.ident()?;
                e = Expr::Member(Box::new(e), m, true);
            } else if self.at_pun(".") {
                self.i += 1;
                let m = self.ident()?;
                e = Expr::Member(Box::new(e), m, false);
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn primary(&mut self) -> CResult<Expr> {
        match self.peek().k.clone() {
            Tok::N(v) => {
                self.i += 1;
                Ok(Expr::Lit(v))
            }
            Tok::F(v) => {
                self.i += 1;
                Ok(Expr::F(v))
            }
            Tok::Ch(v) => {
                self.i += 1;
                Ok(Expr::Lit(v))
            }
            Tok::EmptyCh => bail!(self.peek().ln, "empty char literal only valid as a statement header"),
            Tok::S(bs) => {
                self.i += 1;
                let id = self.intern(bs);
                Ok(Expr::Str(id))
            }
            Tok::P(x) if x == "(" => {
                self.i += 1;
                let e = self.assign_expr()?;
                self.want(")")?;
                Ok(e)
            }
            Tok::Idx(name) if name == "sizeof" => {
                self.i += 1;
                let paren = self.eat("(");
                if self.at_type() {
                    let ty = self.parse_sizeof_type()?;
                    if paren {
                        self.want(")")?;
                    }
                    Ok(Expr::Lit(self.ty.size(ty)))
                } else if paren {
                    let base = self.ident()?;
                    let mut chain = Vec::new();
                    while self.eat(".") {
                        chain.push(self.ident()?);
                    }
                    self.want(")")?;
                    Ok(Expr::SizeOfPending { base, chain, stars: 0 })
                } else {
                    let base = self.ident()?;
                    let mut chain = Vec::new();
                    while self.eat(".") {
                        chain.push(self.ident()?);
                    }
                    Ok(Expr::SizeOfPending { base, chain, stars: 0 })
                }
            }
            Tok::Idx(name) if name == "offset" => {
                self.i += 1;
                self.want("(")?;
                let base = self.ident()?;
                let mut chain = Vec::new();
                if self.eat(".") {
                    chain.push(self.ident()?);
                }
                while self.eat(".") {
                    chain.push(self.ident()?);
                }
                self.want(")")?;
                let base_ty = if base == "lastclass" {
                    self.lastclass
                } else {
                    self.ty.lookup(&base)
                };
                if let Some(mut bt) = base_ty {
                    let mut total = 0i64;
                    let mut ok = true;
                    for m in &chain {
                        if let Some((mt, off)) = self.ty.member(bt, m) {
                            total += off;
                            bt = mt;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if ok && !chain.is_empty() {
                        return Ok(Expr::Lit(total as u64));
                    }
                }
                let mut parts = vec![base];
                parts.extend(chain);
                Ok(Expr::OffsetPending(parts))
            }
            Tok::Idx(name) => {
                self.i += 1;
                match name.as_str() {
                    "TRUE" | "true" | "ON" => Ok(Expr::Lit(1)),
                    "FALSE" | "false" | "OFF" | "NULL" | "null" => Ok(Expr::Lit(0)),
                    _ => Ok(Expr::Id(name)),
                }
            }
            t => bail!(self.peek().ln, "unexpected {:?} in expression", t),
        }
    }

    fn unary(&mut self) -> CResult<Expr> {
        match self.peek().k.clone() {
            Tok::P(x) if x == "(" => {
                if self.type_at(1) {
                    bail!(self.peek().ln, "HolyC casts are postfix: write x(U8*), not (U8*)x");
                }
                self.postfix()
            }
            Tok::P(x) if x == "++" || x == "--" => {
                self.i += 1;
                let op = if x == "++" { "+=" } else { "-=" };
                Ok(Expr::Asg(Some(op.into()), Box::new(self.unary()?), Box::new(Expr::Lit(1))))
            }
            Tok::P(x) if x == "&" => {
                self.i += 1;
                Ok(Expr::Addr(Box::new(self.unary()?)))
            }
            Tok::P(x) if x == "-" => {
                self.i += 1;
                Ok(Expr::Neg(Box::new(self.unary()?)))
            }
            Tok::P(x) if x == "!" => {
                self.i += 1;
                Ok(Expr::Not(Box::new(self.unary()?)))
            }
            Tok::P(x) if x == "~" => {
                self.i += 1;
                Ok(Expr::Inv(Box::new(self.unary()?)))
            }
            Tok::P(x) if x == "*" => {
                self.i += 1;
                Ok(Expr::Deref(Box::new(self.unary()?)))
            }
            Tok::P(x) if x == "+" => {
                self.i += 1;
                self.unary()
            }
            _ => self.postfix(),
        }
    }

    fn bin_expr(&mut self, min_bp: u8) -> CResult<Expr> {
        let mut lhs = self.unary()?;
        let mut chaining = false;
        loop {
            let op = match &self.peek().k {
                Tok::P(p) => p.clone(),
                _ => break,
            };
            let bp = match bin_bp(&op) {
                Some(bp) if bp >= min_bp => bp,
                _ => break,
            };
            self.i += 1;
            let rhs = self.bin_expr(bp + 1)?;
            let relational = matches!(op.as_str(), "<" | "<=" | ">" | ">=");
            if relational && chaining {
                lhs = match lhs {
                    Expr::Bin(o, a, b) => Expr::Chain(a, vec![(o, *b), (op, rhs)]),
                    Expr::Chain(a, mut links) => {
                        links.push((op, rhs));
                        Expr::Chain(a, links)
                    }
                    _ => unreachable!(),
                };
                continue;
            }
            chaining = relational;
            if op == "&&" || op == "||" {
                lhs = Expr::Log(op == "&&", Box::new(lhs), Box::new(rhs));
            } else {
                lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
            }
        }
        Ok(lhs)
    }

    fn assign_expr(&mut self) -> CResult<Expr> {
        let lhs = self.bin_expr(0)?;
        let op = match &self.peek().k {
            Tok::P(p)
                if matches!(
                    p.as_str(),
                    "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | "<<=" | ">>="
                ) =>
            {
                Some(p.clone())
            }
            _ => None,
        };
        if op.is_none() {
            return Ok(lhs);
        }
        self.i += 1;
        let rhs = self.assign_expr()?;
        Ok(Expr::Asg(op, Box::new(lhs), Box::new(rhs)))
    }
}

fn init_is_const(i: &Init) -> bool {
    match i {
        Init::Empty => true,
        Init::Expr(e) => matches!(e, Expr::Str(_) | Expr::F(_)) || const_val(e).is_some(),
        Init::List(v) => v.iter().all(init_is_const),
    }
}

fn bin_bp(op: &str) -> Option<u8> {
    // TempleOS order, loosest first.
    Some(match op {
        "||" => 1,
        "^^" => 2,
        "&&" => 3,
        "==" | "!=" => 4,
        "<" | "<=" | ">" | ">=" => 5,
        "+" | "-" => 6,
        "|" => 7,
        "^" => 8,
        "&" => 9,
        "*" | "/" | "%" => 10,
        "`" | "<<" | ">>" => 11,
        _ => return None,
    })
}

const TOP: &str = "$top";

// ================================================================= codegen ==

enum Fix {
    Label { at: u32, end: u32, lbl: u32 },    // rel32 field at `at..at+4`, instr ends at `end`
    CallFn { at: u32, end: u32, idx: usize }, // E8 rel32 call to internal fn
    Abs { at: u32, addr: Abs },               // 8-byte movabs imm64 (address of data/code)
}

enum Abs {
    Str(u32),
    Glob(usize),
    Fn(usize),
}

#[derive(Clone)]
struct Slot {
    ty: Ty,
    off: i64, // negative: bytes from rbp to slot start
}

#[derive(Clone, Copy)]
enum BaseLoc {
    Local(i64),
    Global(usize),
}

struct Cg {
    code: Vec<u8>,
    foff: Vec<u64>, // fn index -> code offset (set when the fn is emitted)

    ty: Types,
    fns: Vec<FnDef>,
    fmap: HashMap<String, usize>,

    api: HashMap<String, u64>,
    api_bare: HashMap<String, u64>,
    // fixed-address kernel statics apps read directly: name -> (addr, bytes)
    api_statics: HashMap<String, (u64, u64)>,

    lmap: HashMap<String, Slot>,
    slot_next: i64,
    frame: u64,
    push_n: u64, // outstanding 64-bit pushes (parity = alignment state)
    line: u32,
    cur_ret: Ty,

    globals: Vec<Global>,
    gmap: HashMap<String, usize>,

    strings: Vec<Vec<u8>>,

    fixes: Vec<Fix>,
    labels: HashMap<u32, u64>,
    next_label: u32,
    gotos: HashMap<String, u32>,
    placed: Vec<String>,
    case_labels: Vec<u32>,
}

enum Res {
    Fn(usize),
    Api(u64),
}

enum CallTarget {
    Fn(usize),
    Api(u64),
    Ptr,
}

fn count_ast_nodes(stmts: &[St]) -> usize {
    let mut n = 0;
    for s in stmts {
        n += 1;
        match s {
            St::Blk(v) | St::Switch(_, _, _, _, v) => n += count_ast_nodes(v),
            St::If(_, t, e) => {
                n += count_ast_nodes(core::slice::from_ref(t));
                if let Some(e) = e {
                    n += count_ast_nodes(core::slice::from_ref(e));
                }
            }
            St::While(_, b) => n += count_ast_nodes(core::slice::from_ref(b)),
            St::DoWhile(b, _) => n += count_ast_nodes(core::slice::from_ref(b)),
            St::For(init, _, _, b) => {
                n += count_ast_nodes(core::slice::from_ref(init));
                n += count_ast_nodes(core::slice::from_ref(b));
            }
            St::Try(a, b) => {
                n += count_ast_nodes(core::slice::from_ref(a));
                n += count_ast_nodes(core::slice::from_ref(b));
            }
            _ => {}
        }
    }
    n
}

/// (REX byte, reg field bits) for a SysV integer arg register.
fn arg_reg(k: usize) -> (u8, u8) {
    match k {
        0 => (0x48, 7), // rdi
        1 => (0x48, 6), // rsi
        2 => (0x48, 2), // rdx
        3 => (0x48, 1), // rcx
        4 => (0x4C, 0), // r8: REX.W|R
        _ => (0x4C, 1), // r9: REX.W|R
    }
}

impl Cg {
    fn new(
        ty: Types,
        fns: Vec<FnDef>,
        globals: Vec<Global>,
        strings: Vec<Vec<u8>>,
        api: &HashMap<String, u64>,
    ) -> CResult<Self> {
        let mut fmap = HashMap::new();
        for (i, f) in fns.iter().enumerate() {
            if f.params.len() > 6 {
                bail!(f.line, "fn `{}` has {} params; max 6", f.name, f.params.len());
            }
            fmap.entry(f.name.clone()).or_insert(i);
        }
        let mut api_bare = HashMap::new();
        for k in api.keys() {
            if let Some(bare) = k.strip_prefix("HC_") {
                api_bare.entry(bare.to_string()).or_insert(api[k]);
            }
        }
        let mut api_statics = HashMap::new();
        for (name, bytes) in [("HC_FBADDR", 8u64), ("HC_FBW", 4), ("HC_FBH", 4), ("HC_FBPITCH", 4)] {
            if let Some(&a) = api.get(name) {
                api_statics.insert(name.strip_prefix("HC_").unwrap().to_string(), (a, bytes));
            }
        }
        let mut gmap = HashMap::new();
        for (i, g) in globals.iter().enumerate() {
            if gmap.insert(g.name.clone(), i).is_some() {
                bail!(g.line, "duplicate global `{}`", g.name);
            }
        }
        let mut est_code = 0u64;
        for f in &fns {
            est_code += 32;
            est_code += count_ast_nodes(&f.body) as u64 * 12;
        }
        let est_code = (est_code as usize).max(256).min(1 << 20);
        Ok(Cg {
            code: Vec::with_capacity(est_code),
            foff: Vec::new(),
            ty,
            fns,
            fmap,
            api: api.clone(),
            api_bare,
            api_statics,
            lmap: HashMap::new(),
            slot_next: -8,
            frame: 0,
            push_n: 0,
            line: 0,
            cur_ret: T_I64,
            globals,
            gmap,
            strings,
            fixes: Vec::new(),
            labels: HashMap::new(),
            next_label: 1,
            gotos: HashMap::new(),
            placed: Vec::new(),
            case_labels: Vec::new(),
        })
    }

    fn le(&mut self, lbl: u32) {
        self.labels.insert(lbl, self.code.len() as u64);
    }
    fn lab(&mut self) -> u32 {
        self.next_label += 1;
        self.next_label - 1
    }

    // ---- raw byte helpers ----

    fn b(&mut self, x: u8) {
        self.code.push(x);
    }
    fn bs(&mut self, xs: &[u8]) {
        self.code.extend_from_slice(xs);
    }
    fn r32(&mut self, v: i32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }
    fn imm64(&mut self, v: u64) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }
    fn push_rax(&mut self) {
        self.b(0x50);
        self.push_n += 1;
    }
    fn pop_rcx(&mut self) {
        self.b(0x59);
        self.push_n -= 1;
    }
    fn pop_rax(&mut self) {
        self.b(0x58);
        self.push_n -= 1;
    }

    fn jmp32(&mut self, lbl: u32) {
        self.b(0xE9);
        let at = self.code.len() as u32;
        self.r32(0);
        let end = self.code.len() as u32;
        self.fixes.push(Fix::Label { at, end, lbl });
    }
    fn jcc32(&mut self, cc: u8, lbl: u32) {
        self.bs(&[0x0F, 0x80 | cc]);
        let at = self.code.len() as u32;
        self.r32(0);
        let end = self.code.len() as u32;
        self.fixes.push(Fix::Label { at, end, lbl });
    }

    fn goto_label(&mut self, name: &str) -> u32 {
        if let Some(&l) = self.gotos.get(name) {
            return l;
        }
        let l = self.lab();
        self.gotos.insert(name.to_string(), l);
        l
    }

    fn unsigned(&self, t: Ty) -> bool {
        self.ty.is_unsigned(t)
    }

    fn is_float(&self, t: Ty) -> bool {
        self.ty.is_float(t)
    }

    /// Truncate / extend rax to a cast's width.
    fn narrow(&mut self, ty: Ty) {
        if self.ty.is_float(ty) {
            return;
        }
        let sz = self.ty.size(ty);
        let signed = self.ty.is_signed(ty);
        match sz {
            1 => {
                if signed {
                    self.bs(&[0x48, 0x0F, 0xBE, 0xC0]);
                } else {
                    self.bs(&[0x0F, 0xB6, 0xC0]);
                }
            }
            2 => {
                if signed {
                    self.bs(&[0x48, 0x0F, 0xBF, 0xC0]);
                } else {
                    self.bs(&[0x0F, 0xB7, 0xC0]);
                }
            }
            4 => {
                if signed {
                    self.bs(&[0x48, 0x63, 0xC0]);
                } else {
                    self.bs(&[0x89, 0xC0]);
                }
            }
            _ => {}
        }
    }

    fn int_to_f64_bits(&mut self) {
        // cvtsi2sd xmm0, rax ; movq rax, xmm0
        self.bs(&[0xF2, 0x48, 0x0F, 0x2A, 0xC0]);
        self.bs(&[0x66, 0x48, 0x0F, 0x7E, 0xC0]);
    }
    fn f64_bits_to_int(&mut self) {
        // movq xmm0, rax ; cvttsd2si rax, xmm0
        self.bs(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]);
        self.bs(&[0xF2, 0x48, 0x0F, 0x2C, 0xC0]);
    }
    fn convert_value(&mut self, from: Ty, to: Ty) {
        match (self.ty.is_float(from), self.ty.is_float(to)) {
            (false, true) => self.int_to_f64_bits(),
            (true, false) => {
                self.f64_bits_to_int();
                self.narrow(to);
            }
            (false, false) => self.narrow(to),
            (true, true) => {}
        }
    }

    /// lhs bits in rcx, rhs bits in rax. Leaves result bits/bool in rax.
    fn apply_float_bin(&mut self, op: &str) -> CResult<()> {
        // movq xmm0, rcx ; movq xmm1, rax
        self.bs(&[0x66, 0x48, 0x0F, 0x6E, 0xC1]);
        self.bs(&[0x66, 0x48, 0x0F, 0x6E, 0xC8]);
        match op {
            "+" => self.bs(&[0xF2, 0x0F, 0x58, 0xC1]),
            "-" => self.bs(&[0xF2, 0x0F, 0x5C, 0xC1]),
            "*" => self.bs(&[0xF2, 0x0F, 0x59, 0xC1]),
            "/" => self.bs(&[0xF2, 0x0F, 0x5E, 0xC1]),
            "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                self.bs(&[0x66, 0x0F, 0x2E, 0xC1]); // ucomisd xmm0, xmm1
                let cc: u8 = match op {
                    "==" => 0x94,
                    "!=" => 0x95,
                    "<" => 0x92,
                    "<=" => 0x96,
                    ">" => 0x97,
                    _ => 0x93,
                };
                self.bs(&[0x0F, cc, 0xC0]);
                self.bs(&[0x48, 0x0F, 0xB6, 0xC0]);
                return Ok(());
            }
            other => bail!(self.line, "float operator `{other}` not supported"),
        }
        // movq rax, xmm0
        self.bs(&[0x66, 0x48, 0x0F, 0x7E, 0xC0]);
        Ok(())
    }

    fn movabs(&mut self, v: u64) {
        self.bs(&[0x48, 0xB8]);
        self.imm64(v);
    }

    fn sub_rsp_imm(&mut self, v: i32) {
        if v == 0 {
            return;
        }
        if (-128..=127).contains(&v) {
            self.bs(&[0x48, 0x83, 0xEC, v as u8]);
        } else {
            self.bs(&[0x48, 0x81, 0xEC]);
            self.r32(v);
        }
    }
    fn add_rsp_imm(&mut self, v: i32) {
        if v == 0 {
            return;
        }
        if (-128..=127).contains(&v) {
            self.bs(&[0x48, 0x83, 0xC4, v as u8]);
        } else {
            self.bs(&[0x48, 0x81, 0xC4]);
            self.r32(v);
        }
    }

    fn lea_local(&mut self, off: i64) {
        self.bs(&[0x48, 0x8D, 0x85]);
        self.r32(off as i32);
    }

    fn movabs_g(&mut self, g: usize) {
        self.bs(&[0x48, 0xB8]);
        let at = self.code.len() as u32;
        self.imm64(0);
        self.fixes.push(Fix::Abs { at, addr: Abs::Glob(g) });
    }
    fn movabs_str(&mut self, s: u32) {
        self.bs(&[0x48, 0xB8]);
        let at = self.code.len() as u32;
        self.imm64(0);
        self.fixes.push(Fix::Abs { at, addr: Abs::Str(s) });
    }
    fn movabs_fn(&mut self, fi: usize) {
        self.bs(&[0x48, 0xB8]);
        let at = self.code.len() as u32;
        self.imm64(0);
        self.fixes.push(Fix::Abs { at, addr: Abs::Fn(fi) });
    }

    fn test_rax(&mut self) {
        self.bs(&[0x48, 0x85, 0xC0]);
    }
    fn xchg(&mut self) {
        self.bs(&[0x48, 0x91]);
    }
    fn mov_rcx_rax(&mut self) {
        self.bs(&[0x48, 0x89, 0xC1]);
    }
    fn mov_rax_rdx(&mut self) {
        self.bs(&[0x48, 0x89, 0xD0]);
    }
    fn shl_rax(&mut self, k: u8) {
        if k > 0 {
            self.bs(&[0x48, 0xC1, 0xE0, k]);
        }
    }
    fn add_rax_imm(&mut self, v: i64) {
        if v == 0 {
            return;
        }
        if (-128..=127).contains(&v) {
            self.bs(&[0x48, 0x83, 0xC0, v as u8]);
        } else {
            self.bs(&[0x48, 0x81, 0xC0]);
            self.r32(v as i32);
        }
    }
    fn scale_rax(&mut self, sz: u64) {
        if sz <= 1 {
            return;
        }
        if sz.is_power_of_two() {
            self.shl_rax(sz.trailing_zeros() as u8);
        } else {
            // imul rax, rax, imm32
            self.bs(&[0x48, 0x69, 0xC0]);
            self.r32(sz as i32);
        }
    }

    fn zero_reg(&mut self, bits: u8, ex: bool) {
        let rex = if ex { 0x4D } else { 0x48 };
        self.bs(&[rex, 0x31, 0xC0 | (bits << 3) | bits]);
    }

    // ---- memory ops ----

    fn load_local(&mut self, off: i64, ty: Ty) {
        let sz = self.ty.size(ty);
        let signed = self.ty.is_signed(ty);
        match (sz, signed) {
            (1, true) => self.bs(&[0x48, 0x0F, 0xBE, 0x85]),
            (1, false) => self.bs(&[0x48, 0x0F, 0xB6, 0x85]),
            (2, true) => self.bs(&[0x48, 0x0F, 0xBF, 0x85]),
            (2, false) => self.bs(&[0x48, 0x0F, 0xB7, 0x85]),
            (4, true) => self.bs(&[0x48, 0x63, 0x85]),
            (4, false) => self.bs(&[0x8B, 0x85]),
            _ => self.bs(&[0x48, 0x8B, 0x85]),
        }
        self.r32(off as i32);
    }

    fn store_local(&mut self, off: i64, ty: Ty) {
        match self.ty.size(ty) {
            1 => {
                self.bs(&[0x88, 0x85]);
                self.r32(off as i32);
            }
            2 => {
                self.bs(&[0x66, 0x89, 0x85]);
                self.r32(off as i32);
            }
            4 => {
                self.bs(&[0x89, 0x85]);
                self.r32(off as i32);
            }
            _ => {
                self.bs(&[0x48, 0x89, 0x85]);
                self.r32(off as i32);
            }
        }
    }

    /// mov rax <- [base], base = 1(rcx) | 2(rdx)
    fn load_ptr(&mut self, base: u8, ty: Ty) {
        debug_assert!(base == 1 || base == 2);
        let sz = self.ty.size(ty);
        let signed = self.ty.is_signed(ty);
        match (sz, signed) {
            (1, true) => self.bs(&[0x48, 0x0F, 0xBE, base]),
            (1, false) => self.bs(&[0x48, 0x0F, 0xB6, base]),
            (2, true) => self.bs(&[0x48, 0x0F, 0xBF, base]),
            (2, false) => self.bs(&[0x48, 0x0F, 0xB7, base]),
            (4, true) => self.bs(&[0x48, 0x63, base]),
            (4, false) => self.bs(&[0x8B, base]),
            _ => self.bs(&[0x48, 0x8B, base]),
        }
    }

    /// mov [base] <- rax, base = 1(rcx) | 2(rdx)
    fn store_ptr(&mut self, base: u8, ty: Ty) {
        debug_assert!(base == 1 || base == 2);
        match self.ty.size(ty) {
            1 => self.bs(&[0x88, base]),
            2 => self.bs(&[0x66, 0x89, base]),
            4 => self.bs(&[0x89, base]),
            _ => self.bs(&[0x48, 0x89, base]),
        }
    }

    /// lhs in rcx, rhs in rax -> result rax. All widths 64-bit.
    fn apply_bin(&mut self, op: &str, uns: bool) -> CResult<()> {
        match op {
            "`" => self.bs(&[
                0x48, 0x89, 0xC2, // mov rdx, rax (exponent)
                0xB8, 1, 0, 0, 0, // mov eax, 1
                0x48, 0x85, 0xD2, 0x7E, 0x09, // while rdx > 0
                0x48, 0x0F, 0xAF, 0xC1, // imul rax, rcx
                0x48, 0xFF, 0xCA, 0xEB, 0xF2, // dec rdx; loop
            ]),
            "^^" => self.bs(&[
                0x48, 0x85, 0xC9, 0x0F, 0x95, 0xC1,
                0x48, 0x85, 0xC0, 0x0F, 0x95, 0xC0,
                0x30, 0xC8, 0x48, 0x0F, 0xB6, 0xC0,
            ]),
            "+" => self.bs(&[0x48, 0x01, 0xC8]),
            "-" => {
                self.xchg();
                self.bs(&[0x48, 0x29, 0xC8]);
            }
            "*" => self.bs(&[0x48, 0x0F, 0xAF, 0xC1]),
            "&" => self.bs(&[0x48, 0x21, 0xC8]),
            "|" => self.bs(&[0x48, 0x09, 0xC8]),
            "^" => self.bs(&[0x48, 0x31, 0xC8]),
            "<<" => {
                self.xchg();
                self.bs(&[0x48, 0xD3, 0xE0]);
            }
            ">>" => {
                self.xchg();
                self.bs(&[0x48, 0xD3, if uns { 0xE8 } else { 0xF8 }]);
            }
            "/" | "%" => {
                self.xchg();
                if uns {
                    self.bs(&[0x48, 0x31, 0xD2, 0x48, 0xF7, 0xF1]);
                } else {
                    self.bs(&[0x48, 0x99, 0x48, 0xF7, 0xF9]);
                }
                if op == "%" {
                    self.mov_rax_rdx();
                }
            }
            "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                self.xchg();
                self.bs(&[0x48, 0x39, 0xC8]);
                let cc: u8 = match op {
                    "==" => 0x94,
                    "!=" => 0x95,
                    "<" => {
                        if uns {
                            0x92
                        } else {
                            0x9C
                        }
                    }
                    "<=" => {
                        if uns {
                            0x96
                        } else {
                            0x9E
                        }
                    }
                    ">" => {
                        if uns {
                            0x97
                        } else {
                            0x9F
                        }
                    }
                    _ => {
                        if uns {
                            0x93
                        } else {
                            0x9D
                        }
                    }
                };
                self.bs(&[0x0F, cc, 0xC0]);
                self.bs(&[0x48, 0x0F, 0xB6, 0xC0]);
            }
            other => bail!(self.line, "internal: bad op {other}"),
        }
        Ok(())
    }

    // ---- types ----

    fn fn_type_of(&mut self, fi: usize) -> Ty {
        let ret = self.fns[fi].ret;
        let params: Vec<Ty> = self.fns[fi].params.iter().map(|p| p.1).collect();
        let variadic = self.fns[fi].variadic;
        self.ty.fun_ty(ret, params, variadic)
    }

    fn member_info(&mut self, base: &Expr, name: &str, arrow: bool) -> CResult<(Ty, i64)> {
        let bty = self.ety(base)?;
        let obj = if arrow {
            if let Some(e) = self.ty.elem(bty) {
                e
            } else {
                bail!(self.line, "`->` on a non-pointer");
            }
        } else {
            bty
        };
        self.ty
            .member(obj, name)
            .ok_or_else(|| CompileError::new(format!("no member `{name}` in class"), self.line))
    }

    fn ety(&mut self, e: &Expr) -> CResult<Ty> {
        Ok(match e {
            Expr::Lit(_) | Expr::Not(_) | Expr::Log(..) | Expr::Chain(..) | Expr::Skip => T_I64,
            Expr::F(_) => T_F64,
            Expr::SizeOfPending { .. } | Expr::OffsetPending(_) => T_I64,
            Expr::Neg(x) | Expr::Inv(x) => self.ety(x)?,
            Expr::Addr(x) => {
                if let Expr::Id(name) = x.as_ref() {
                    if let Some(&fi) = self.fmap.get(name) {
                        let ft = self.fn_type_of(fi);
                        self.ty.ptr_to(ft)
                    } else if self.resolve_call(name).is_some() {
                        let ft = self.ty.fun_ty(T_I64, vec![], true);
                        self.ty.ptr_to(ft)
                    } else {
                        let t = self.ety(x)?;
                        self.ty.ptr_to(t)
                    }
                } else {
                    let t = self.ety(x)?;
                    self.ty.ptr_to(t)
                }
            }
            Expr::Bin(op, l, r) => {
                let mut a = self.ety(l)?;
                let mut b = self.ety(r)?;
                a = self.ty.decay(a);
                b = self.ty.decay(b);
                match op.as_str() {
                    "==" | "!=" | "<" | "<=" | ">" | ">=" | "^^" => T_I64,
                    "-" if self.ty.is_ptr(a) && self.ty.is_ptr(b) => T_I64,
                    "+" if self.ty.is_ptr(a) => a,
                    "-" if self.ty.is_ptr(a) => a,
                    "+" if self.ty.is_ptr(b) => b,
                    _ if self.ty.is_float(a) || self.ty.is_float(b) => T_F64,
                    _ if self.unsigned(a) || self.unsigned(b) => T_U64,
                    _ => T_I64,
                }
            }
            Expr::Str(_) => self.ty.ptr_to(T_U8),
            Expr::Cast(t, _) => *t,
            Expr::Id(name) => {
                if let Some(slot) = self.lmap.get(name) {
                    slot.ty
                } else if let Some(&g) = self.gmap.get(name) {
                    self.globals[g].ty
                } else if let Some((_, 8)) = self.api_statics.get(name) {
                    self.ty.ptr_to(T_U8)
                } else if self.api_statics.contains_key(name) {
                    T_U32
                } else if let Some(fi) = self.fmap.get(name).copied() {
                    self.fns[fi].ret
                } else {
                    T_I64
                }
            }
            Expr::Call(name, _) => {
                if let Some(&fi) = self.fmap.get(name) {
                    self.fns[fi].ret
                } else {
                    let vty = self
                        .lmap
                        .get(name)
                        .map(|s| s.ty)
                        .or_else(|| self.gmap.get(name).map(|&g| self.globals[g].ty));
                    if let Some(vty) = vty {
                        let ft = if self.ty.is_ptr(vty) {
                            self.ty.elem(vty).unwrap_or(vty)
                        } else {
                            vty
                        };
                        self.ty.fun_sig(ft).map(|x| x.0).unwrap_or(T_I64)
                    } else {
                        T_I64
                    }
                }
            }
            Expr::CallPtr(f, _) => {
                let ft = self.ety(f)?;
                let ft = if self.ty.is_ptr(ft) {
                    self.ty.elem(ft).unwrap_or(T_I64)
                } else {
                    ft
                };
                if let Some((ret, _, _)) = self.ty.fun_sig(ft) {
                    ret
                } else {
                    T_I64
                }
            }
            Expr::Deref(x) => {
                let t = self.ety(x)?;
                if let Some(e) = self.ty.elem(t) {
                    e
                } else {
                    T_U64
                }
            }
            Expr::Index(a, _) => {
                let t = self.ety(a)?;
                if let Some(e) = self.ty.elem(t) {
                    e
                } else {
                    T_U64
                }
            }
            Expr::Member(base, name, arrow) => {
                let (mt, _) = self.member_info(base, name, *arrow)?;
                mt
            }
            Expr::Asg(_, l, _) => self.ety(l)?,
            Expr::Inc(x, _) => self.ety(x)?,
        })
    }

    fn resolve_sizeof(&mut self, base: &str, chain: &[String], stars: u32) -> CResult<u64> {
        let mut ty = if let Some(t) = self.ty.lookup(base) {
            t
        } else if let Some(slot) = self.lmap.get(base) {
            slot.ty
        } else if let Some(&g) = self.gmap.get(base) {
            self.globals[g].ty
        } else if let Some(&(_, bytes)) = self.api_statics.get(base) {
            if bytes == 8 {
                self.ty.ptr_to(T_U8)
            } else {
                T_U32
            }
        } else {
            bail!(self.line, "sizeof: unknown type or variable `{base}`");
        };
        for _ in 0..stars {
            ty = self.ty.ptr_to(ty);
        }
        for m in chain {
            let obj = if self.ty.is_ptr(ty) {
                self.ty.elem(ty).unwrap_or(ty)
            } else {
                ty
            };
            let (mt, _) = self
                .ty
                .member(obj, m)
                .ok_or_else(|| CompileError::new(format!("sizeof: no member `{m}`"), self.line))?;
            ty = mt;
        }
        Ok(self.ty.size(ty))
    }

    fn resolve_offset(&mut self, parts: &[String]) -> CResult<u64> {
        if parts.len() < 2 {
            bail!(self.line, "offset expects offset(Class.member)");
        }
        let mut ty = self
            .ty
            .lookup(&parts[0])
            .ok_or_else(|| CompileError::new(format!("offset: unknown class `{}`", parts[0]), self.line))?;
        let mut total = 0i64;
        for m in &parts[1..] {
            let (mt, off) = self
                .ty
                .member(ty, m)
                .ok_or_else(|| CompileError::new(format!("offset: no member `{m}`"), self.line))?;
            total += off;
            ty = mt;
        }
        Ok(total as u64)
    }

    // ---- call pipeline ----

    fn resolve_call(&self, name: &str) -> Option<Res> {
        if let Some(&fi) = self.fmap.get(name) {
            return Some(Res::Fn(fi));
        }
        if let Some(&a) = self.api.get(name) {
            return Some(Res::Api(a));
        }
        if let Some(&a) = self.api_bare.get(name) {
            return Some(Res::Api(a));
        }
        if let Some(&a) = self.api_bare.get(&name.to_uppercase()) {
            return Some(Res::Api(a));
        }
        None
    }

    fn set_r10(&mut self, n: usize) {
        // mov r10d, imm32 (zero-extends to r10)
        self.bs(&[0x41, 0xBA]);
        self.r32(n as i32);
    }

    fn emit_call(&mut self, name: &str, args: &[Expr]) -> CResult<()> {
        let res = self.resolve_call(name).ok_or_else(|| {
            CompileError::new(
                format!("unknown function `{name}` (not defined here and not a kernel API)"),
                self.line,
            )
        })?;
        let (out_args, set_r10, target) = match res {
            Res::Fn(fi) => {
                let fdecl = self.fns[fi].clone();
                let params = &fdecl.params;
                if !fdecl.variadic && args.len() > params.len() {
                    bail!(self.line, "`{name}` takes {} args, got {}", params.len(), args.len());
                }
                if fdecl.variadic && args.len() > 6 {
                    bail!(self.line, "`{name}` takes at most 6 args");
                }
                let fixed = params.len();
                let mut out = Vec::with_capacity(args.len().max(fixed));
                for k in 0..fixed {
                    let a = match args.get(k) {
                        Some(a) if !matches!(a, Expr::Skip) => a.clone(),
                        _ => params[k].2.clone().ok_or_else(|| {
                            CompileError::new(format!("`{name}`: missing argument {}", k + 1), self.line)
                        })?,
                    };
                    let pty = params[k].1;
                    let a = if !self.ty.is_aggregate(pty) && self.ety(&a).map(|at| at != pty).unwrap_or(false) {
                        Expr::Cast(pty, Box::new(a))
                    } else {
                        a
                    };
                    out.push(a);
                }
                if fdecl.variadic {
                    for k in fixed..args.len() {
                        if matches!(args[k], Expr::Skip) {
                            bail!(self.line, "`{name}`: omitted variadic argument");
                        }
                        out.push(args[k].clone());
                    }
                }
                let r10 = fdecl.variadic;
                (out, r10, CallTarget::Fn(fi))
            }
            Res::Api(a) => {
                let mut out = Vec::new();
                for x in args {
                    if matches!(x, Expr::Skip) {
                        bail!(self.line, "`{name}` does not have default arguments");
                    }
                    out.push(x.clone());
                }
                (out, false, CallTarget::Api(a))
            }
        };
        self.emit_call_with(&out_args, target, set_r10, false)?;
        Ok(())
    }

    fn emit_call_ptr(&mut self, f: &Expr, args: &[Expr]) -> CResult<()> {
        let mut out = Vec::new();
        for x in args {
            if matches!(x, Expr::Skip) {
                bail!(self.line, "function pointer call cannot omit arguments");
            }
            out.push(x.clone());
        }
        if out.len() > 6 {
            bail!(self.line, "function pointer call takes at most 6 args");
        }
        self.eval(f)?;
        self.push_rax(); // function address sits below arguments
        self.emit_call_with(&out, CallTarget::Ptr, true, true)?;
        Ok(())
    }

    fn emit_call_with(
        &mut self,
        args: &[Expr],
        target: CallTarget,
        set_r10: bool,
        fn_on_stack: bool,
    ) -> CResult<()> {
        let n = args.len();
        if n > 6 {
            bail!(self.line, "call takes at most 6 args");
        }
        for a in args {
            self.eval(a)?;
            self.push_rax();
        }
        let odd = self.push_n % 2 == 1;
        if odd {
            self.sub_rsp_imm(8);
        }
        let pad: i32 = if odd { 8 } else { 0 };
        for k in 0..n {
            let disp = (8 * (n - 1 - k)) as i64 + pad as i64;
            let (rex, rb) = arg_reg(k);
            self.bs(&[rex, 0x8B, 0x40 | (rb << 3) | 0x04, 0x24]);
            self.b(disp as u8);
        }
        for r in n..6 {
            let (_, rb) = arg_reg(r);
            self.zero_reg(rb, r >= 4);
        }
        if set_r10 {
            self.set_r10(n);
        }
        match target {
            CallTarget::Fn(fi) => self.call_fn(fi),
            CallTarget::Api(a) => self.call_api(a),
            CallTarget::Ptr => {
                debug_assert!(fn_on_stack);
                let disp = (8 * n) as i32 + pad;
                // mov r11, [rsp+disp8]
                self.bs(&[0x4C, 0x8B, 0x5C, 0x24, disp as u8]);
                // call r11
                self.bs(&[0x41, 0xFF, 0xD3]);
            }
        }
        let extra = if fn_on_stack { 1 } else { 0 };
        let rel = 8 * (n + extra) as i32 + if odd { 8 } else { 0 };
        self.add_rsp_imm(rel);
        if self.push_n < (n + extra) as u64 {
            bail!(
                self.line,
                "internal: releasing {} arg pushes with push_n={}",
                n + extra,
                self.push_n
            );
        }
        self.push_n -= (n + extra) as u64;
        Ok(())
    }

    fn call_fn(&mut self, idx: usize) {
        self.b(0xE8);
        let at = self.code.len() as u32;
        self.r32(0);
        let end = self.code.len() as u32;
        self.fixes.push(Fix::CallFn { at, end, idx });
    }
    fn call_api(&mut self, addr: u64) {
        let here = LOAD_BASE + HDR_LEN + self.code.len() as u64 + 5;
        let rel = (addr as i64) - (here as i64);
        self.b(0xE8);
        self.r32(rel as i32);
    }

    // ---- locals ----

    fn slot_alloc(&mut self, name: &str, ty: Ty) -> i64 {
        let size = self.ty.size(ty);
        let pad = if size == 0 { 8 } else { (size + 7) & !7 };
        self.slot_next -= pad as i64;
        let off = self.slot_next;
        self.lmap.insert(name.to_string(), Slot { ty, off });
        off
    }

    fn collect_locals(&mut self, stmts: &[St]) {
        for s in stmts {
            match s {
                St::Decl(d) => {
                    let ty = d.ty;
                    self.slot_alloc(&d.name, ty);
                }
                St::Blk(v) | St::Switch(_, _, _, _, v) => self.collect_locals(v),
                St::If(_, t, e) => {
                    self.collect_locals(core::slice::from_ref(t));
                    if let Some(e) = e {
                        self.collect_locals(core::slice::from_ref(e));
                    }
                }
                St::While(_, b) => self.collect_locals(core::slice::from_ref(b)),
                St::DoWhile(b, _) => self.collect_locals(core::slice::from_ref(b)),
                St::For(init, _, _, b) => {
                    self.collect_locals(core::slice::from_ref(init));
                    self.collect_locals(core::slice::from_ref(b));
                }
                St::Try(a, b) => {
                    self.collect_locals(core::slice::from_ref(a));
                    self.collect_locals(core::slice::from_ref(b));
                }
                _ => {}
            }
        }
    }

    // ---- prologue/epilogue ----

    fn epilogue(&mut self) {
        self.bs(&[0x48, 0x89, 0xEC]);
        self.b(0x5D);
        self.b(0xC3);
    }

    fn emit_fn(&mut self, fi: usize) -> CResult<()> {
        let f = self.fns[fi].clone();
        self.foff.push(self.code.len() as u64);
        self.frame = 0;
        self.push_n = 0;
        self.lmap.clear();
        self.slot_next = -48;
        self.line = f.line;
        self.cur_ret = f.ret;

        self.collect_locals(&f.body);
        for (pname, pty, _) in &f.params {
            self.slot_alloc(pname, *pty);
        }
        let variadic_slots = if f.variadic {
            let argc_off = self.slot_alloc("argc", T_I64);
            let argv_ty = self.ty.ptr_to(T_I64);
            let argv_off = self.slot_alloc("argv", argv_ty);
            Some((argc_off, argv_off))
        } else {
            None
        };
        let slots = ((self.slot_next.abs() as u64) + 15) & !15;
        self.frame = 48 + slots;
        if self.frame > 0x100_000 {
            let fr = self.frame;
            bail!(f.line, "fn `{}` local frame too large ({})", f.name, fr);
        }

        self.b(0x55); // push rbp
        self.bs(&[0x48, 0x89, 0xE5]); // mov rbp, rsp
        self.bs(&[0x48, 0x81, 0xEC]);
        self.r32(self.frame as i32);
        let save: [&[u8]; 6] = [
            &[0x48, 0x89, 0x7C, 0x24],
            &[0x48, 0x89, 0x74, 0x24],
            &[0x48, 0x89, 0x54, 0x24],
            &[0x48, 0x89, 0x4C, 0x24],
            &[0x4C, 0x89, 0x44, 0x24],
            &[0x4C, 0x89, 0x4C, 0x24],
        ];
        for (k, enc) in save.iter().enumerate() {
            self.bs(enc);
            self.b((8 * k) as u8);
        }
        if slots > 0 {
            self.bs(&[0x48, 0x8D, 0xBC, 0x24]);
            self.r32(48);
            self.bs(&[0x48, 0x31, 0xC0]);
            self.bs(&[0xFC]);
            self.bs(&[0xB9]);
            self.r32(slots as i32);
            self.bs(&[0xF3, 0xAA]);
        }
        for (k, (pname, _, _)) in f.params.iter().enumerate() {
            let Some(off) = self.lmap.get(pname).map(|s| s.off) else {
                bail!(f.line, "param slot missing: {pname}");
            };
            self.bs(&[0x48, 0x8B, 0x44, 0x24, (8 * k) as u8]);
            self.bs(&[0x48, 0x89, 0x85]);
            self.r32(off as i32);
        }
        if let Some((argc_off, argv_off)) = variadic_slots {
            // mov rax, r10 -> argc
            self.bs(&[0x4C, 0x89, 0xD0]);
            self.store_local(argc_off, T_I64);
            // argv = rbp - frame (the saved arg register area)
            self.lea_local(-(self.frame as i64));
            let ptrty = self.ty.ptr_to(T_I64);
            self.store_local(argv_off, ptrty);
        }

        self.gotos.clear();
        self.placed.clear();
        for s in &f.body {
            self.emit_stmt(s, None, None)?;
        }
        if let Some(name) = self.gotos.keys().find(|k| !self.placed.contains(k)) {
            bail!(f.line, "goto to missing label `{name}`");
        }
        self.bs(&[0x48, 0x31, 0xC0]);
        self.epilogue();
        Ok(())
    }

    // ---- initializers & lvalues ----

    fn store_at(&mut self, base: BaseLoc, off: i64, ty: Ty) -> CResult<()> {
        match base {
            BaseLoc::Local(boff) => {
                self.store_local(boff + off, ty);
                Ok(())
            }
            BaseLoc::Global(g) => {
                self.push_rax(); // value
                self.movabs_g(g);
                self.add_rax_imm(off);
                self.mov_rcx_rax();
                self.pop_rax();
                self.store_ptr(1, ty);
                Ok(())
            }
        }
    }

    fn store_imm_byte(&mut self, base: BaseLoc, off: i64, val: u8) -> CResult<()> {
        match base {
            BaseLoc::Local(boff) => {
                // mov byte [rbp+disp32], imm8
                self.bs(&[0xC6, 0x85]);
                self.r32((boff + off) as i32);
                self.b(val);
            }
            BaseLoc::Global(g) => {
                self.movabs_g(g);
                self.add_rax_imm(off);
                self.bs(&[0xC6, 0x00, val]);
            }
        }
        Ok(())
    }

    fn emit_init_at(&mut self, base: BaseLoc, off: i64, ty: Ty, init: &Init) -> CResult<()> {
        match init {
            Init::Empty => Ok(()),
            Init::List(items) => {
                if let Some(elem) = self.ty.array_len(ty).and(self.ty.elem(ty)) {
                    let n = self.ty.array_len(ty).unwrap_or(items.len() as u64) as usize;
                    let esz = self.ty.size(elem) as i64;
                    for (i, item) in items.iter().enumerate() {
                        if i >= n {
                            break;
                        }
                        self.emit_init_at(base, off + i as i64 * esz, elem, item)?;
                    }
                    Ok(())
                } else if let Some(ci) = self.ty.class_idx(ty) {
                    let c = self.ty.classes[ci].clone();
                    if c.is_union {
                        if let (Some(first), Some(m)) = (items.first(), c.members.first()) {
                            self.emit_init_at(base, off + m.offset, m.ty, first)?;
                        }
                        Ok(())
                    } else {
                        for (idx, m) in c.members.iter().enumerate() {
                            if let Some(item) = items.get(idx) {
                                self.emit_init_at(base, off + m.offset, m.ty, item)?;
                            }
                        }
                        Ok(())
                    }
                } else if let Some(first) = items.first() {
                    self.emit_init_at(base, off, ty, first)
                } else {
                    Ok(())
                }
            }
            Init::Expr(e) => {
                if self.ty.is_array(ty) {
                    let elem = self.ty.elem(ty).unwrap_or(T_U8);
                    if let Expr::Str(sid) = e {
                        if self.ty.size(elem) == 1 {
                            let bytes = self.strings[*sid as usize].clone();
                            let n = self.ty.size(ty) as usize;
                            for i in 0..bytes.len().min(n) {
                                self.store_imm_byte(base, off + i as i64, bytes[i])?;
                            }
                            return Ok(());
                        }
                    }
                    bail!(self.line, "array must be initialized with a list or string literal");
                }
                if self.ty.is_class(ty) {
                    bail!(self.line, "class must be initialized with a brace list");
                }
                let rt = self.ety(e)?;
                self.eval(e)?;
                self.convert_value(rt, ty);
                self.store_at(base, off, ty)?;
                Ok(())
            }
        }
    }

    fn emit_index_addr(&mut self, a: &Expr, ix: &Expr) -> CResult<()> {
        let at = self.ety(a)?;
        let elem = self.ty.elem(at).unwrap_or(T_U64);
        let esz = self.ty.size(elem);
        self.eval(a)?;
        self.push_rax();
        self.eval(ix)?;
        self.scale_rax(esz);
        self.pop_rcx();
        self.bs(&[0x48, 0x01, 0xC8]); // add rax, rcx
        Ok(())
    }

    fn emit_member_addr(&mut self, base: &Expr, name: &str, arrow: bool) -> CResult<(Ty, i64)> {
        let (mt, off) = self.member_info(base, name, arrow)?;
        if arrow {
            self.eval(base)?;
        } else {
            match base {
                Expr::Id(_)
                | Expr::Deref(_)
                | Expr::Index(..)
                | Expr::Member(..)
                | Expr::Str(_)
                | Expr::Cast(..) => self.emit_addr(base)?,
                _ => self.eval(base)?,
            }
        }
        if off != 0 {
            self.add_rax_imm(off);
        }
        Ok((mt, off))
    }

    /// Leave the address of an lvalue expression in rax.
    fn emit_addr(&mut self, e: &Expr) -> CResult<()> {
        match e {
            Expr::Id(name) => {
                if let Some(slot) = self.lmap.get(name) {
                    let off = slot.off;
                    self.lea_local(off);
                } else if let Some(&g) = self.gmap.get(name) {
                    self.movabs_g(g);
                } else if let Some(res) = self.resolve_call(name) {
                    match res {
                        Res::Fn(fi) => self.movabs_fn(fi),
                        Res::Api(a) => self.movabs(a),
                    }
                } else if let Some(&(addr, _)) = self.api_statics.get(name) {
                    self.movabs(addr);
                } else {
                    bail!(self.line, "unknown identifier `{name}`");
                }
            }
            Expr::Deref(p) => self.eval(p)?,
            Expr::Index(a, i) => self.emit_index_addr(a, i)?,
            Expr::Member(b, name, arrow) => {
                self.emit_member_addr(b, name, *arrow)?;
            }
            Expr::Str(sid) => self.movabs_str(*sid),
            Expr::Cast(_, x) => self.emit_addr(x)?,
            other => bail!(self.line, "cannot take the address of {other:?}"),
        }
        Ok(())
    }

    fn lvalue_ty(&mut self, e: &Expr) -> CResult<Ty> {
        match e {
            Expr::Id(name) => {
                if let Some(slot) = self.lmap.get(name) {
                    Ok(slot.ty)
                } else if let Some(&g) = self.gmap.get(name) {
                    Ok(self.globals[g].ty)
                } else {
                    bail!(self.line, "unknown variable `{name}`");
                }
            }
            Expr::Deref(p) => {
                let t = self.ety(p)?;
                Ok(self.ty.elem(t).unwrap_or(T_U64))
            }
            Expr::Index(a, _) => {
                let t = self.ety(a)?;
                Ok(self.ty.elem(t).unwrap_or(T_U64))
            }
            Expr::Member(b, name, arrow) => {
                let (mt, _) = self.member_info(b, name, *arrow)?;
                Ok(mt)
            }
            other => bail!(self.line, "invalid assignment target: {other:?}"),
        }
    }

    fn copy_memory(&mut self, size: u64) {
        // dst in rcx, src in rax. Uses rdx as scratch.
        let mut off = 0u64;
        while off + 8 <= size {
            // mov rdx, [rax+off]
            match off {
                0 => self.bs(&[0x48, 0x8B, 0x10]),
                o if o <= 127 => self.bs(&[0x48, 0x8B, 0x50, o as u8]),
                o => {
                    self.bs(&[0x48, 0x8B, 0x90]);
                    self.r32(o as i32);
                }
            }
            // mov [rcx+off], rdx
            match off {
                0 => self.bs(&[0x48, 0x89, 0x11]),
                o if o <= 127 => self.bs(&[0x48, 0x89, 0x51, o as u8]),
                o => {
                    self.bs(&[0x48, 0x89, 0x91]);
                    self.r32(o as i32);
                }
            }
            off += 8;
        }
        while off < size {
            // mov dl, [rax+off]
            match off {
                0 => self.bs(&[0x8A, 0x10]),
                o if o <= 127 => self.bs(&[0x8A, 0x50, o as u8]),
                o => {
                    self.bs(&[0x8A, 0x90]);
                    self.r32(o as i32);
                }
            }
            // mov [rcx+off], dl
            match off {
                0 => self.bs(&[0x88, 0x11]),
                o if o <= 127 => self.bs(&[0x88, 0x51, o as u8]),
                o => {
                    self.bs(&[0x88, 0x91]);
                    self.r32(o as i32);
                }
            }
            off += 1;
        }
    }

    // ---- statements ----

    fn emit_stmt(&mut self, s: &St, brk: Option<u32>, cnt: Option<u32>) -> CResult<()> {
        match s {
            St::Empty => {}
            St::Asm => bail!(self.line, "TempleOS asm blocks are not implemented"),
            St::Expr(e) => self.eval(e)?,
            St::Decl(d) => {
                if let Some(init) = &d.init {
                    let Some(slot) = self.lmap.get(&d.name).cloned() else {
                        bail!(self.line, "unknown local `{}`", d.name);
                    };
                    self.emit_init_at(BaseLoc::Local(slot.off), 0, d.ty, init)?;
                }
            }
            St::GlobalInit(g, init) => {
                let ty = self.globals[*g].ty;
                self.emit_init_at(BaseLoc::Global(*g), 0, ty, init)?;
            }
            St::Blk(v) => {
                for x in v {
                    self.emit_stmt(x, brk, cnt)?;
                }
            }
            St::If(c, t, e) => {
                self.eval(c)?;
                self.test_rax();
                let lelse = self.lab();
                self.jcc32(0x4, lelse);
                self.emit_stmt(t, brk, cnt)?;
                if let Some(els) = e {
                    let lend = self.lab();
                    self.jmp32(lend);
                    self.le(lelse);
                    self.emit_stmt(els, brk, cnt)?;
                    self.le(lend);
                } else {
                    self.le(lelse);
                }
            }
            St::While(c, body) => {
                let ltop = self.lab();
                let lend = self.lab();
                self.le(ltop);
                self.eval(c)?;
                self.test_rax();
                self.jcc32(0x4, lend);
                self.emit_stmt(body, Some(lend), Some(ltop))?;
                self.jmp32(ltop);
                self.le(lend);
            }
            St::DoWhile(body, c) => {
                let ltop = self.lab();
                let lcont = self.lab();
                let lend = self.lab();
                self.le(ltop);
                self.emit_stmt(body, Some(lend), Some(lcont))?;
                self.le(lcont);
                self.eval(c)?;
                self.test_rax();
                self.jcc32(0x5, ltop);
                self.le(lend);
            }
            St::For(init, cond, post, body) => {
                self.emit_stmt(init, brk, cnt)?;
                let ltop = self.lab();
                let lcont = self.lab();
                let lend = self.lab();
                self.le(ltop);
                if let Some(c) = cond {
                    self.eval(c)?;
                    self.test_rax();
                    self.jcc32(0x4, lend);
                }
                self.emit_stmt(body, Some(lend), Some(lcont))?;
                self.le(lcont);
                if let Some(p) = post {
                    self.eval(p)?;
                }
                self.jmp32(ltop);
                self.le(lend);
            }
            St::Ret(e) => {
                let rt = if let Some(e) = e {
                    let rt = self.ety(e)?;
                    self.eval(e)?;
                    rt
                } else {
                    self.bs(&[0x48, 0x31, 0xC0]);
                    T_I64
                };
                let want = self.cur_ret;
                if !self.ty.is_aggregate(want) {
                    self.convert_value(rt, want);
                }
                self.epilogue();
            }
            St::Brk => {
                let t = match brk {
                    Some(t) => t,
                    None => bail!(self.line, "break outside loop/switch"),
                };
                self.jmp32(t);
            }
            St::Goto(name) => {
                let l = self.goto_label(name);
                self.jmp32(l);
            }
            St::Label(name) => {
                if self.placed.contains(name) {
                    bail!(self.line, "duplicate label `{name}`");
                }
                let l = self.goto_label(name);
                self.le(l);
                self.placed.push(name.clone());
            }
            St::Case(k) => {
                let l = self
                    .case_labels
                    .get(*k)
                    .copied()
                    .ok_or_else(|| CompileError::new("case outside switch", self.line))?;
                self.le(l);
            }
            St::Switch(var, cases, default, _groups, body) => {
                let count = cases.len() + default.is_some() as usize;
                let labels: Vec<u32> = (0..count).map(|_| self.lab()).collect();
                let end = self.lab();
                let value = Box::new(Expr::Id(var.clone()));
                for &(lo, hi, k) in cases {
                    let cmp = |op: &str, v: i64| {
                        Box::new(Expr::Bin(op.into(), value.clone(), Box::new(Expr::Lit(v as u64))))
                    };
                    self.eval(&Expr::Log(true, cmp(">=", lo), cmp("<=", hi)))?;
                    self.test_rax();
                    self.jcc32(0x5, labels[k]);
                }
                self.jmp32(default.map_or(end, |k| labels[k]));
                let outer = core::mem::replace(&mut self.case_labels, labels);
                for x in body {
                    self.emit_stmt(x, Some(end), cnt)?;
                }
                self.case_labels = outer;
                self.le(end);
            }
            St::Cont => {
                let t = match cnt {
                    Some(t) => t,
                    None => bail!(self.line, "continue outside loop"),
                };
                self.jmp32(t);
            }
            St::Try(_, _) => bail!(self.line, "HolyC try/catch is not implemented"),
        }
        Ok(())
    }

    // ---- expressions ----

    fn eval(&mut self, e: &Expr) -> CResult<()> {
        let pn0 = self.push_n;
        self.emit_eval(e)?;
        if self.push_n != pn0 {
            self.push_n = pn0;
            bail!(self.line, "internal: expression leaked stack pushes (push_n imbalance)");
        }
        Ok(())
    }

    fn emit_eval(&mut self, e: &Expr) -> CResult<()> {
        match e {
            Expr::Lit(v) => self.movabs(*v),
            Expr::F(f) => self.movabs(f.to_bits()),
            Expr::Str(id) => self.movabs_str(*id),
            Expr::SizeOfPending { base, chain, stars } => {
                let sz = self.resolve_sizeof(base, chain, *stars)?;
                self.movabs(sz);
            }
            Expr::OffsetPending(parts) => {
                let off = self.resolve_offset(parts)?;
                self.movabs(off);
            }
            Expr::Id(name) => {
                let this = name.clone();
                if let Some(slot) = self.lmap.get(&this).cloned() {
                    if self.ty.is_aggregate(slot.ty) {
                        self.lea_local(slot.off);
                    } else {
                        self.load_local(slot.off, slot.ty);
                    }
                } else if let Some(&g) = self.gmap.get(&this) {
                    let gty = self.globals[g].ty;
                    self.movabs_g(g);
                    if !self.ty.is_aggregate(gty) {
                        self.mov_rcx_rax();
                        self.load_ptr(1, gty);
                    }
                } else if let Some(&(addr, bytes)) = self.api_statics.get(&this) {
                    self.bs(&[0x48, 0xB8]);
                    self.imm64(addr);
                    self.mov_rcx_rax();
                    if bytes == 8 {
                        let t = self.ty.ptr_to(T_U64);
                        self.load_ptr(1, t);
                    } else {
                        self.load_ptr(1, T_U32);
                    }
                } else if self.resolve_call(&this).is_some() {
                    self.emit_call(&this, &[])?;
                } else if self.strings.is_empty() {
                    bail!(self.line, "unknown identifier `{this}`");
                } else {
                    bail!(self.line, "unknown identifier `{this}`");
                }
            }
            Expr::Call(n, args) => {
                let name = n.clone();
                if self.resolve_call(&name).is_some() {
                    self.emit_call(&name, args)?;
                } else if self.lmap.contains_key(&name) || self.gmap.contains_key(&name) {
                    self.emit_call_ptr(&Expr::Id(name), args)?;
                } else {
                    self.emit_call(&name, args)?;
                }
            }
            Expr::CallPtr(f, args) => self.emit_call_ptr(f, args)?,
            Expr::Cast(t, x) => {
                let xt = self.ety(x)?;
                self.eval(x)?;
                self.convert_value(xt, *t);
            }
            Expr::Skip => bail!(self.line, "omitted arguments only work on functions with defaults"),
            Expr::Addr(x) => {
                self.emit_addr(x)?;
            }
            Expr::Chain(first, links) => {
                let (no, end) = (self.lab(), self.lab());
                let mut lt = self.ety(first)?;
                self.eval(first)?;
                self.push_rax();
                for (op, x) in links {
                    let rt = self.ety(x)?;
                    self.eval(x)?;
                    self.pop_rcx();
                    self.push_rax();
                    self.apply_bin(op, self.unsigned(lt) || self.unsigned(rt))?;
                    self.test_rax();
                    self.jcc32(0x4, no);
                    lt = rt;
                }
                self.pop_rcx();
                self.movabs(1);
                self.jmp32(end);
                self.le(no);
                self.b(0x59);
                self.movabs(0);
                self.le(end);
            }
            Expr::Neg(x) => {
                if let Expr::Lit(v) = x.as_ref() {
                    self.movabs((*v as i64).wrapping_neg() as u64);
                    return Ok(());
                }
                let xt = self.ety(x)?;
                self.eval(x)?;
                if self.is_float(xt) {
                    // xor sign bit
                    self.bs(&[0x48, 0xB9]);
                    self.imm64(0x8000_0000_0000_0000);
                    self.bs(&[0x48, 0x31, 0xC8]);
                } else {
                    self.bs(&[0x48, 0xF7, 0xD8]);
                }
            }
            Expr::Not(x) => {
                if let Expr::Lit(v) = x.as_ref() {
                    self.movabs(((*v) == 0) as u64);
                    return Ok(());
                }
                self.eval(x)?;
                self.test_rax();
                self.bs(&[0x0F, 0x94, 0xC0]);
                self.bs(&[0x48, 0x0F, 0xB6, 0xC0]);
            }
            Expr::Inv(x) => {
                if let Expr::Lit(v) = x.as_ref() {
                    self.movabs(!v);
                    return Ok(());
                }
                self.eval(x)?;
                self.bs(&[0x48, 0xF7, 0xD0]);
            }
            Expr::Deref(x) => {
                let t = self.ety(x)?;
                let elem = self.ty.elem(t).unwrap_or(T_U64);
                self.eval(x)?;
                if self.ty.is_aggregate(elem) {
                    // expression value is the address of the aggregate
                } else {
                    self.mov_rcx_rax();
                    self.load_ptr(1, elem);
                }
            }
            Expr::Index(a, i) => {
                let at = self.ety(a)?;
                let elem = self.ty.elem(at).unwrap_or(T_U64);
                self.emit_index_addr(a, i)?;
                if !self.ty.is_aggregate(elem) {
                    self.mov_rcx_rax();
                    self.load_ptr(1, elem);
                }
            }
            Expr::Member(base, name, arrow) => {
                let (mt, _) = self.emit_member_addr(base, name, *arrow)?;
                if !self.ty.is_aggregate(mt) {
                    self.mov_rcx_rax();
                    self.load_ptr(1, mt);
                }
            }
            Expr::Bin(op, l, r) => {
                if let (Expr::Lit(a), Expr::Lit(b)) = (l.as_ref(), r.as_ref()) {
                    if let Some(v) = const_val_bin(op.as_str(), *a, *b) {
                        self.movabs(v);
                        return Ok(());
                    }
                }
                let mut lt = self.ety(l)?;
                let mut rt = self.ety(r)?;
                lt = self.ty.decay(lt);
                rt = self.ty.decay(rt);
                let op = op.clone();
                let flt = self.is_float(lt) || self.is_float(rt);
                if flt && matches!(op.as_str(), "+" | "-" | "*" | "/" | "==" | "!=" | "<" | "<=" | ">" | ">=") {
                    self.eval(l)?;
                    if !self.is_float(lt) {
                        self.int_to_f64_bits();
                    }
                    self.push_rax();
                    self.eval(r)?;
                    if !self.is_float(rt) {
                        self.int_to_f64_bits();
                    }
                    self.pop_rcx();
                    self.apply_float_bin(&op)?;
                } else if self.ty.is_ptr(lt) && self.ty.is_ptr(rt) && op == "-" {
                    self.eval(l)?;
                    self.push_rax();
                    self.eval(r)?;
                    self.pop_rcx();
                    self.apply_bin("-", false)?;
                    let esz = self.ty.elem(lt).map(|e| self.ty.size(e)).unwrap_or(1).max(1);
                    if esz.is_power_of_two() {
                        let shift = esz.trailing_zeros() as u8;
                        if shift > 0 {
                            self.bs(&[0x48, 0xC1, 0xF8, shift]);
                        }
                    } else {
                        self.bs(&[0x48, 0xB9]);
                        self.imm64(esz);
                        self.bs(&[0x48, 0x99, 0x48, 0xF7, 0xF9]);
                    }
                } else if self.ty.is_ptr(lt) && (op == "+" || op == "-") {
                    self.eval(l)?;
                    self.push_rax();
                    self.eval(r)?;
                    let esz = self.ty.elem(lt).map(|e| self.ty.size(e)).unwrap_or(1);
                    self.scale_rax(esz);
                    self.pop_rcx();
                    if op == "+" {
                        self.bs(&[0x48, 0x01, 0xC8]);
                    } else {
                        self.bs(&[0x48, 0xF7, 0xD8]);
                        self.bs(&[0x48, 0x01, 0xC8]);
                    }
                } else if self.ty.is_ptr(rt) && op == "+" {
                    self.eval(l)?;
                    self.push_rax();
                    self.eval(r)?;
                    self.pop_rcx();
                    self.bs(&[0x48, 0x91]); // xchg rax, rcx: rax=int, rcx=ptr
                    let esz = self.ty.elem(rt).map(|e| self.ty.size(e)).unwrap_or(1);
                    self.scale_rax(esz);
                    self.bs(&[0x48, 0x01, 0xC8]);
                } else {
                    self.eval(l)?;
                    self.push_rax();
                    self.eval(r)?;
                    self.pop_rcx();
                    let uns = if op == ">>" {
                        self.unsigned(lt)
                    } else {
                        self.unsigned(lt) || self.unsigned(rt)
                    };
                    self.apply_bin(&op, uns)?;
                }
            }
            Expr::Log(is_and, l, r) => {
                if let (Expr::Lit(a), Expr::Lit(b)) = (l.as_ref(), r.as_ref()) {
                    let v = if *is_and {
                        (*a != 0 && *b != 0) as u64
                    } else {
                        (*a != 0 || *b != 0) as u64
                    };
                    self.movabs(v);
                    return Ok(());
                }
                let is_and = *is_and;
                let lfalse = self.lab();
                let lend = self.lab();
                self.eval(l)?;
                self.test_rax();
                if is_and {
                    self.jcc32(0x4, lfalse);
                    self.eval(r)?;
                    self.test_rax();
                    self.jcc32(0x4, lfalse);
                    self.movabs(1);
                    self.jmp32(lend);
                    self.le(lfalse);
                    self.movabs(0);
                    self.le(lend);
                } else {
                    self.jcc32(0x5, lfalse);
                    self.eval(r)?;
                    self.test_rax();
                    self.jcc32(0x5, lfalse);
                    self.movabs(0);
                    self.jmp32(lend);
                    self.le(lfalse);
                    self.movabs(1);
                    self.le(lend);
                }
            }
            Expr::Asg(op, l, r) => {
                let opv = op.clone();
                self.assign(opv, l, r)?;
            }
            Expr::Inc(x, d) => self.incr(x, *d)?,
        }
        Ok(())
    }

    fn assign(&mut self, op: Option<String>, l: &Expr, r: &Expr) -> CResult<()> {
        let lt = self.lvalue_ty(l)?;
        if self.ty.is_aggregate(lt) {
            if self.ty.is_array(lt) {
                bail!(self.line, "array assignment not supported");
            }
            match op.as_deref() {
                None | Some("=") => {
                    let size = self.ty.size(lt);
                    self.emit_addr(l)?;
                    self.push_rax(); // dst
                    let rt = self.ety(r)?;
                    if rt != lt && !(self.ty.is_aggregate(rt)) {
                        // evaluate scalar then store? class copy expects address
                    }
                    self.eval(r)?; // rax = src address for class
                    self.pop_rcx(); // dst
                    self.copy_memory(size);
                    return Ok(());
                }
                _ => bail!(self.line, "compound assignment on class not supported"),
            }
        }
        match op.as_deref() {
            None | Some("=") => {
                let rt = self.ety(r)?;
                self.emit_addr(l)?;
                self.push_rax();
                self.eval(r)?;
                self.convert_value(rt, lt);
                self.pop_rcx();
                self.store_ptr(1, lt);
            }
            Some(comp_op) => {
                self.emit_addr(l)?;
                self.push_rax(); // addr
                self.mov_rcx_rax();
                self.load_ptr(1, lt); // old
                self.push_rax(); // old
                let rt = self.ety(r)?;
                self.eval(r)?;
                if !self.ty.is_float(lt) || !self.ty.is_float(rt) {
                    self.convert_value(rt, lt);
                }
                self.pop_rcx(); // old lhs
                let comp = &comp_op[..comp_op.len() - 1];
                if self.is_float(lt) {
                    self.apply_float_bin(comp)?;
                } else {
                    if self.ty.is_ptr(lt) && (comp == "+" || comp == "-") {
                        let esz = self.ty.elem(lt).map(|e| self.ty.size(e)).unwrap_or(1);
                        self.scale_rax(esz);
                    }
                    self.apply_bin(comp, self.unsigned(lt))?;
                    self.narrow(lt);
                }
                self.pop_rcx(); // addr
                self.store_ptr(1, lt);
            }
        }
        Ok(())
    }

    fn incr(&mut self, x: &Expr, d: i64) -> CResult<()> {
        let t = self.lvalue_ty(x)?;
        if self.ty.is_aggregate(t) {
            bail!(self.line, "++/-- not supported on aggregate");
        }
        if self.is_float(t) {
            // old = x; x = x +/- 1.0; result old
            self.emit_addr(x)?;
            self.push_rax();
            self.mov_rcx_rax();
            self.load_ptr(1, t);
            self.push_rax(); // old
            // lhs bits in rcx, rhs 1.0 bits in rax
            self.bs(&[0x48, 0xB9]);
            self.imm64(1.0f64.to_bits());
            self.bs(&[0x48, 0xB8]);
            self.imm64(1.0f64.to_bits());
            self.apply_float_bin(if d >= 0 { "+" } else { "-" })?;
            // addr at [rsp+8]
            self.bs(&[0x48, 0x8B, 0x4C, 0x24, 0x08]);
            self.store_ptr(1, t);
            self.pop_rax();
            self.pop_rcx();
            return Ok(());
        }
        let step = if self.ty.is_ptr(t) {
            self.ty.elem(t).map(|e| self.ty.size(e)).unwrap_or(1) as i64 * d
        } else {
            d
        };
        self.emit_addr(x)?;
        self.push_rax(); // addr
        self.mov_rcx_rax();
        self.load_ptr(1, t); // old
        self.push_rax(); // old
        self.add_rax_imm(step);
        self.bs(&[0x48, 0x8B, 0x4C, 0x24, 0x08]); // mov rcx, [rsp+8] (addr)
        self.store_ptr(1, t);
        self.pop_rax(); // old result
        self.pop_rcx(); // drop addr
        Ok(())
    }
}

// ================================================================ finalize ==

fn encode_global_init(
    data: &mut [u8],
    start: usize,
    ty: Ty,
    init: &Init,
    types: &Types,
    strings: &[Vec<u8>],
    soff: &[u64],
    data_base: u64,
    line: u32,
) -> CResult<()> {
    match init {
        Init::Empty => Ok(()),
        Init::List(items) => {
            if let Some(elem) = types.array_len(ty).and(types.elem(ty)) {
                let n = types.array_len(ty).unwrap_or(items.len() as u64) as usize;
                let esz = types.size(elem) as usize;
                for (i, item) in items.iter().enumerate() {
                    if i >= n {
                        break;
                    }
                    encode_global_init(
                        data,
                        start + i * esz,
                        elem,
                        item,
                        types,
                        strings,
                        soff,
                        data_base,
                        line,
                    )?;
                }
                Ok(())
            } else if let Some(ci) = types.class_idx(ty) {
                let c = &types.classes[ci];
                if c.is_union {
                    if let (Some(first), Some(m)) = (items.first(), c.members.first()) {
                        encode_global_init(
                            data,
                            (start as i64 + m.offset) as usize,
                            m.ty,
                            first,
                            types,
                            strings,
                            soff,
                            data_base,
                            line,
                        )?;
                    }
                    Ok(())
                } else {
                    for (idx, m) in c.members.iter().enumerate() {
                        if let Some(item) = items.get(idx) {
                            encode_global_init(
                                data,
                                (start as i64 + m.offset) as usize,
                                m.ty,
                                item,
                                types,
                                strings,
                                soff,
                                data_base,
                                line,
                            )?;
                        }
                    }
                    Ok(())
                }
            } else if let Some(first) = items.first() {
                encode_global_init(data, start, ty, first, types, strings, soff, data_base, line)
            } else {
                Ok(())
            }
        }
        Init::Expr(e) => {
            if types.is_array(ty) {
                let elem = types.elem(ty).unwrap_or(T_U8);
                if let Expr::Str(sid) = e {
                    if types.size(elem) == 1 {
                        let bytes = &strings[*sid as usize];
                        let n = types.size(ty) as usize;
                        let m = bytes.len().min(n);
                        data[start..start + m].copy_from_slice(&bytes[..m]);
                        return Ok(());
                    }
                }
                bail!(line, "global array initializer must be a constant list or string");
            }
            if types.is_class(ty) {
                bail!(line, "global class initializer must be a brace list");
            }
            let v = match e {
                Expr::Str(sid) => Some(data_base + soff[*sid as usize]),
                Expr::F(f) => Some(f.to_bits()),
                _ => const_val(e),
            };
            let Some(v) = v else {
                bail!(line, "global initializers must be constant or a string literal");
            };
            let sz = types.size(ty) as usize;
            if sz == 0 || start + sz > data.len() {
                return Ok(());
            }
            let bs: Vec<u8> = match sz {
                1 => vec![v as u8],
                2 => (v as u16).to_le_bytes().to_vec(),
                4 => (v as u32).to_le_bytes().to_vec(),
                _ => v.to_le_bytes().to_vec(),
            };
            let m = bs.len().min(sz);
            data[start..start + m].copy_from_slice(&bs[..m]);
            Ok(())
        }
    }
}

fn finalize(mut cg: Cg) -> CResult<Vec<u8>> {
    let code_len = cg.code.len() as u64;

    // --- assemble data section ---
    let mut data: Vec<u8> = Vec::new();
    let mut goff = Vec::new();
    for g in &cg.globals {
        while data.len() % 8 != 0 {
            data.push(0);
        }
        goff.push(data.len() as u64);
        let size = cg.ty.size(g.ty) as usize;
        data.resize(data.len() + size, 0);
    }
    let mut soff = vec![0u64; cg.strings.len()];
    for (i, s) in cg.strings.iter().enumerate() {
        soff[i] = data.len() as u64;
        data.extend_from_slice(s);
    }

    let data_base = LOAD_BASE + HDR_LEN + code_len;

    // --- bake static global initializers ---
    for (gi, g) in cg.globals.iter().enumerate() {
        if let Some(init) = &g.init {
            let start = goff[gi] as usize;
            encode_global_init(
                &mut data,
                start,
                g.ty,
                init,
                &cg.ty,
                &cg.strings,
                &soff,
                data_base,
                g.line,
            )?;
        }
    }

    let data_off = HDR_LEN + code_len;

    // --- patch fixes ---
    for fix in cg.fixes.drain(..) {
        match fix {
            Fix::Label { at, end, lbl } => {
                let Some(target) = cg.labels.get(&lbl) else {
                    bail!(0, "internal: label {lbl} never placed");
                };
                let rel = *target as i64 - (end as i64);
                cg.code[at as usize..at as usize + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }
            Fix::CallFn { at, end, idx } => {
                let rel = cg.foff[idx] as i64 - end as i64;
                cg.code[at as usize..at as usize + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }
            Fix::Abs { at, addr } => {
                let a = match addr {
                    Abs::Str(s) => data_base + soff[s as usize],
                    Abs::Glob(g) => data_base + goff[g],
                    Abs::Fn(fi) => LOAD_BASE + HDR_LEN + cg.foff[fi],
                };
                cg.code[at as usize..at as usize + 8].copy_from_slice(&a.to_le_bytes());
            }
        }
    }

    // --- blob ---
    let entry_idx = cg
        .fmap
        .get(TOP)
        .or_else(|| cg.fmap.get("Main"))
        .copied()
        .unwrap_or_else(|| {
            cg.fns
                .iter()
                .position(|f| f.name.eq_ignore_ascii_case("main"))
                .unwrap_or(0)
        });
    let entry_off = HDR_LEN + cg.foff[entry_idx];

    let mut blob: Vec<u8> =
        Vec::with_capacity((HDR_LEN + code_len + data.len() as u64) as usize);
    blob.extend_from_slice(&HDR_MAGIC.to_le_bytes());
    blob.extend_from_slice(&(entry_off as u32).to_le_bytes());
    blob.extend_from_slice(&((HDR_LEN + code_len + data.len() as u64) as u32).to_le_bytes());
    blob.extend_from_slice(&(data_off as u32).to_le_bytes());
    blob.extend_from_slice(&cg.code);
    blob.extend_from_slice(&data);
    Ok(blob)
}

fn const_val_bin(op: &str, a: u64, b: u64) -> Option<u64> {
    let (x, y) = (a as i64, b as i64);
    Some(
        (match op {
            "+" => x.wrapping_add(y),
            "-" => x.wrapping_sub(y),
            "*" => x.wrapping_mul(y),
            "/" => {
                if y == 0 {
                    return None;
                }
                x / y
            }
            "%" => {
                if y == 0 {
                    return None;
                }
                x % y
            }
            "<<" => x << (y & 63),
            ">>" => x >> (y & 63),
            "&" => x & y,
            "|" => x | y,
            "^" => x ^ y,
            "<" => (x < y) as i64,
            "<=" => (x <= y) as i64,
            ">" => (x > y) as i64,
            ">=" => (x >= y) as i64,
            "==" => (x == y) as i64,
            "!=" => (x != y) as i64,
            _ => return None,
        }) as u64,
    )
}

fn const_val(e: &Expr) -> Option<u64> {
    Some(match e {
        Expr::Lit(v) => *v,
        Expr::Neg(x) => (const_val(x)? as i64).wrapping_neg() as u64,
        Expr::Inv(x) => !(const_val(x)?),
        Expr::Not(x) => (const_val(x)? == 0) as u64,
        Expr::Cast(_, x) => const_val(x)?,
        Expr::Bin(op, a, b) => const_val_bin(op, const_val(a)?, const_val(b)?)?,
        Expr::Log(is_and, a, b) => {
            let (x, y) = (const_val(a)?, const_val(b)?);
            (if *is_and { x != 0 && y != 0 } else { x != 0 || y != 0 }) as u64
        }
        _ => return None,
    })
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;

    #[test]
    fn compiles_reference_language_features() {
        // Adapted from the public HolyC overview: default arguments, call
        // without parentheses, string-statement printing, Bool, chained
        // comparisons, and the HolyC power operator.
        let src = br#"
            U0 Count(I64 n=3) {
                I64 i;
                for (i=0; i<n; i++) "Line %d\n", i;
            }
            I64 Main() {
                Bool yes=TRUE;
                I64 x=7;
                Count;
                if (5<x<10) "range\n";
                "power %d\n", 2`3;
                return yes;
            }
        "#;
        let mut loader = |_: &str, _: &str| None;
        let mut api = HashMap::new();
        api.insert("HC_Print".to_string(), 0x1000);
        let blob = compile(src, "overview.HC", &mut loader, &api)
            .expect("overview HolyC example should compile");
        assert!(blob.len() > 16);
        assert_eq!(&blob[..4], b"HC01");
    }

    #[test]
    fn compiles_classes_and_switch_ranges() {
        let src = br#"
            class Pt { I64 x,y; };
            I64 Main() {
                Pt p;
                p.x=3; p.y=4;
                switch (p.x) {
                    case 1 ... 2: p.y=8;
                    case 3: p.y=9;
                    default: p.y=0;
                }
                return p.y;
            }
        "#;
        let mut loader = |_: &str, _: &str| None;
        let blob = compile(src, "class-switch.HC", &mut loader, &HashMap::new())
            .expect("HolyC class and switch example should compile");
        assert!(blob.len() > 16);
        assert_eq!(&blob[..4], b"HC01");
    }
}
