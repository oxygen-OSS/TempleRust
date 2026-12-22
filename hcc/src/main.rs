// -------------------------------------------------------------------------

//! hcc — an ahead-of-time compiler for the HolyC subset used by this OS.
//!
//! hcc reads an `.HC` source file plus the kernel's fixed-address API table
//! (`build/kernel_api.nm`) and emits a flat x86-64 blob with an HC01 header
//! — no linker, no object files, no relocations, exactly TempleOS AOT:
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
//! Apps run in ring 0 in one address space and may scribble anywhere,
//! including the framebuffer statics at 0x68000.
//!
//! Data model: everything is a signed-agnostic 64-bit integer in `rax`.
//! Binary ops go through push/pop; a compiler-tracked outstanding-push
//! counter makes stack alignment deterministic: one `sub rsp,8` when odd.
//! Locals live at fixed RBP offsets and are zeroed by the prologue.

use std::collections::HashMap;
use std::fs;
use std::process::exit;

mod lexparse {
    /// Token / lexer / parser subdream — kept in one module for simplicity.
    use super::*;

    pub fn lex(src: &[u8], name: &str) -> Vec<T> {
        match src.iter().position(|&b| b == 0) {
            None => Lex::new(src).run(),
            _ => {
                eprintln!("hcc: {name}: NUL byte in source is not supported");
                exit(1);
            }
        }
    }

    pub fn parse(src: &[u8], name: &str) -> (Vec<Global>, Vec<FnDef>, Vec<Vec<u8>>) {
        let ts = lex(src, name);
        let mut p = P { ts, i: 0, fns: vec![], globals: vec![], strings: vec![], strmap: HashMap::new() };
        p.program(name);
        (p.globals, p.fns, p.strings)
    }
}

// ======================================================== main data types ==

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum B {
    Void,
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
}

impl B {
    fn size(self) -> u64 {
        match self {
            B::U8 | B::I8 => 1,
            B::U16 | B::I16 => 2,
            B::U32 | B::I32 => 4,
            B::U64 | B::I64 | B::Void => 8,
        }
    }
    fn signed(self) -> bool {
        matches!(self, B::I8 | B::I16 | B::I32 | B::I64)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ty {
    B(B),
    P(B),
}

impl Ty {
    fn base(self) -> B {
        match self {
            Ty::B(b) | Ty::P(b) => b,
        }
    }
    fn is_ptr(self) -> bool {
        matches!(self, Ty::P(_))
    }
    fn bytes(self) -> u64 {
        match self {
            Ty::B(b) => b.size(),
            Ty::P(_) => 8,
        }
    }
}

fn load_shape(ty: Ty) -> u64 {
    // 1 byte / 2 word / 4 dword / 8 qword load widths.
    match ty {
        Ty::B(b) => b.size(),
        Ty::P(_) => 8,
    }
}

// =============================================================== constants ==

const LOAD_BASE: u64 = 0x200_000;
const HDR_MAGIC: u32 = 0x3130_4348;
const HDR_LEN: u64 = 16;

fn fail(msg: &str, line: u32) -> ! {
    eprintln!("hcc: error: {} (line {})", msg, line);
    exit(1);
}

// ==================================================================== lexer ==

#[derive(Clone, Debug)]
enum Tok {
    Idx(String),
    N(u64),
    Ch(u64),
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
    fn err(&self, m: &str) -> ! {
        fail(m, self.ln)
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
    fn skip_ws(&mut self) {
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
                        self.err("unterminated /* comment");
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
    }
    fn escape(&mut self) -> u8 {
        let s = self.next();
        match s {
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
                    self.err("\\x with no digits");
                }
                v as u8
            }
            other => other,
        }
    }

    fn run(mut self) -> Vec<T> {
        let mut out = Vec::new();
        loop {
            self.skip_ws();
            if self.eof() {
                break;
            }
            let ln = self.ln;
            let c = self.peek();
            if c == b'#' {
                self.err("preprocessor directives (#include, #define, #exe) are not supported");
            }
            let k = if c.is_ascii_alphabetic() || c == b'_' {
                let mut s = Vec::new();
                while self.peek().is_ascii_alphanumeric() || self.peek() == b'_' {
                    s.push(self.next());
                }
                Tok::Idx(String::from_utf8_lossy(&s).into_owned())
            } else if c.is_ascii_digit() {
                let mut v: u64 = 0;
                if c == b'0' && (self.peek2() == b'x' || self.peek2() == b'X') {
                    self.next();
                    self.next();
                    if !self.peek().is_ascii_hexdigit() {
                        self.err("hex digits expected after 0x");
                    }
                    while self.peek().is_ascii_hexdigit() {
                        let d = (self.peek() as char).to_digit(16).unwrap() as u64;
                        v = v * 16 + d;
                        self.next();
                    }
                } else {
                    while self.peek().is_ascii_digit() {
                        v = v * 10 + (self.next() - b'0') as u64;
                    }
                }
                Tok::N(v)
            } else if c == b'"' {
                self.next();
                let mut bs = Vec::new();
                while self.peek() != b'"' {
                    if self.eof() || self.peek() == b'\n' {
                        self.err("unterminated string");
                    }
                    if self.peek() == b'\\' {
                        self.next();
                        let e = self.escape();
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
                        self.err("bad char literal");
                    }
                    let ch = self.next();
                    let ch = if ch == b'\\' { self.escape() } else { ch };
                    v |= (ch as u64) << (8 * n);
                    n += 1;
                }
                self.next();
                Tok::Ch(v)
            } else {
                let two = [c, self.peek2()];
                let is_two = matches!(&two[..], b"<<" | b">>" | b"==" | b"!=" | b"<=" | b">="
                    | b"&&" | b"||" | b"++" | b"--" | b"+=" | b"-=" | b"*=" | b"/=" | b"%="
                    | b"&=" | b"|=" | b"^=" | b"^^");
                let three = self.b.get(self.i..self.i + 3).unwrap_or(b"");
                if matches!(three, b"<<=" | b">>=" | b"...") {
                    let t = String::from_utf8_lossy(three).into_owned();
                    self.i += 3;
                    Tok::P(t)
                } else if is_two {
                    self.next();
                    self.next();
                    Tok::P(String::from_utf8_lossy(two.as_slice()).into_owned())
                } else if b"(){}[];,=+-*/%<>!~&|^:`".contains(&c) {
                    self.next();
                    Tok::P((c as char).to_string())
                } else {
                    self.err(&format!("unexpected character {:?}", c as char));
                }
            };
            out.push(T { k, ln });
        }
        out
    }
}

// ======================================================================= AST ==

#[derive(Clone, Debug)]
enum Expr {
    Lit(u64),
    Str(u32),
    Id(String),
    Call(String, Vec<Expr>),
    Cast(Ty, Box<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Inv(Box<Expr>),
    Deref(Box<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Bin(String, Box<Expr>, Box<Expr>),
    Log(bool, Box<Expr>, Box<Expr>),
    Asg(Option<String>, Box<Expr>, Box<Expr>),
    Inc(Box<Expr>, i64),
    Addr(Box<Expr>),
    Chain(Box<Expr>, Vec<(String, Expr)>),
    Skip, // omitted argument: f(,3)
}

#[derive(Clone, Debug)]
struct Decl {
    name: String,
    ty: Ty,
    elems: u64,
    init: Option<Expr>,
}

#[derive(Clone, Debug)]
enum St {
    Empty,
    Expr(Expr),
    Decl(Decl),
    If(Expr, Box<St>, Option<Box<St>>),
    While(Expr, Box<St>),
    For(Box<St>, Option<Expr>, Option<Expr>, Box<St>),
    Ret(Option<Expr>),
    Brk,
    Cont,
    Blk(Vec<St>),
    Switch(String, Vec<(i64, i64, usize)>, Option<usize>, Vec<St>),
    Case(usize),
    Goto(String),
    Label(String),
}

#[derive(Clone, Debug)]
struct FnDef {
    name: String,
    ret: B,
    line: u32,
    params: Vec<(String, Ty, Option<Expr>)>,
    body: Vec<St>,
}

#[derive(Debug)]
struct Global {
    name: String,
    ty: Ty,
    elems: u64,
    init: Option<Expr>,
    line: u32,
}

// ==================================================================== parser ==

const TYPES: [&str; 9] = ["U0", "U8", "U16", "U32", "U64", "I8", "I16", "I32", "I64"];

struct P {
    ts: Vec<T>,
    i: usize,
    fns: Vec<FnDef>,
    globals: Vec<Global>,
    strings: Vec<Vec<u8>>,
    strmap: HashMap<Vec<u8>, u32>,
}

impl P {
    fn peek(&self) -> &T {
        &self.ts[self.i.min(self.ts.len() - 1)]
    }
    fn at_pun(&self, p: &str) -> bool {
        matches!(&self.peek().k, Tok::P(x) if x == p)
    }
    fn at_type(&self) -> bool {
        matches!(&self.peek().k, Tok::Idx(x) if TYPES.contains(&x.as_str()))
    }
    fn eat(&mut self, p: &str) -> bool {
        if self.at_pun(p) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn want(&mut self, p: &str) {
        let ln = self.peek().ln;
        if !self.eat(p) {
            fail(&format!("expected `{p}`"), ln);
        }
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(&self.peek().k, Tok::Idx(s) if s == kw)
    }

    fn pun_at(&self, k: usize, p: &str) -> bool {
        matches!(self.ts.get(self.i + k).map(|t| &t.k), Some(Tok::P(x)) if x == p)
    }
    fn type_at(&self, k: usize) -> bool {
        matches!(self.ts.get(self.i + k).map(|t| &t.k), Some(Tok::Idx(x)) if TYPES.contains(&x.as_str()))
    }

    fn case_value(&mut self) -> i64 {
        self.const_expr() as i64
    }

    fn switch(&mut self, ln: u32) -> St {
        self.i += 1;
        let close = if self.eat("[") { "]" } else { self.want("("); ")" };
        let value = self.assign_expr();
        self.want(close);
        self.want("{");
        let var = format!("$switch{}", self.i);
        let (mut cases, mut default, mut body) = (Vec::new(), None, Vec::new());
        let (mut next, mut label) = (0i64, 0usize);
        while !self.at_pun("}") {
            if self.is_kw("case") {
                self.i += 1;
                let lo = if self.at_pun(":") { next } else { self.case_value() };
                let hi = if self.eat("...") { self.case_value() } else { lo };
                self.want(":");
                next = hi.wrapping_add(1);
                cases.push((lo, hi, label));
                body.push(St::Case(label));
                label += 1;
            } else if self.is_kw("default") {
                self.i += 1;
                self.want(":");
                default = Some(label);
                body.push(St::Case(label));
                label += 1;
            } else if self.is_kw("start") || self.is_kw("end") {
                fail("sub_switch start:/end: blocks are not supported yet", self.peek().ln);
            } else if self.i >= self.ts.len() {
                fail("unterminated switch", ln);
            } else {
                body.push(self.statement(true));
            }
        }
        self.want("}");
        let tmp = Decl { name: var.clone(), ty: Ty::B(B::I64), elems: 0, init: Some(value) };
        St::Blk(vec![St::Decl(tmp), St::Switch(var, cases, default, body)])
    }

    fn ident(&mut self) -> String {
        let ln = self.peek().ln;
        let s = match &self.peek().k {
            Tok::Idx(s) => s.clone(),
            t => fail(&format!("expected identifier, found {:?}", t), ln),
        };
        self.i += 1;
        s
    }

    fn type_base(&mut self) -> B {
        let ln = self.peek().ln;
        let s = match &self.peek().k {
            Tok::Idx(s) => s.clone(),
            t => fail(&format!("expected type, found {:?}", t), ln),
        };
        let b = match s.as_str() {
            "U0" => B::Void,
            "U8" => B::U8,
            "U16" => B::U16,
            "U32" => B::U32,
            "U64" => B::U64,
            "I8" => B::I8,
            "I16" => B::I16,
            "I32" => B::I32,
            "I64" => B::I64,
            _ => fail(&format!("unknown type `{s}`"), ln),
        };
        self.i += 1;
        b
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

    fn const_expr(&mut self) -> u64 {
        let e = self.assign_expr();
        const_val(&e).unwrap_or_else(|| {
            fail("expected compile-time constant expression", self.peek().ln)
        })
    }

    /// declarator after base type: `*p[10] = 0`
    fn decl_one(&mut self, base: B) -> Decl {
        let mut ptr = false;
        while self.eat("*") {
            ptr = true;
        }
        let name = self.ident();
        let mut elems = 0u64;
        if self.eat("[") {
            elems = self.const_expr();
            self.want("]");
        }
        let mut init = None;
        if self.eat("=") {
            init = Some(self.assign_expr());
        }
        Decl { name, ty: if ptr { Ty::P(base) } else { Ty::B(base) }, elems, init }
    }

    fn stmt_or_block(&mut self, loop_ok: bool) -> St {
        if self.at_pun("{") {
            self.i += 1;
            let mut v = Vec::new();
            self.block_body(&mut v, loop_ok);
            self.want("}");
            return St::Blk(v);
        }
        self.statement(loop_ok)
    }

    fn block_body(&mut self, v: &mut Vec<St>, loop_ok: bool) {
        while !self.at_pun("}") && self.i < self.ts.len() {
            v.push(self.statement(loop_ok));
        }
    }

    fn statement(&mut self, loop_ok: bool) -> St {
        let ln = self.peek().ln;
        if self.at_type() {
            let b = self.type_base();
            let mut decls = Vec::new();
            loop {
                let d = self.decl_one(b);
                if d.init.is_some() && d.elems > 0 {
                    fail("array initializers are not supported (use assignment loops)", ln);
                }
                decls.push(d);
                if !self.eat(",") {
                    break;
                }
            }
            self.want(";");
            if decls.len() == 1 {
                return St::Decl(decls.remove(0));
            }
            return St::Blk(decls.into_iter().map(St::Decl).collect());
        }
        if self.eat(";") {
            return St::Empty;
        }
        if self.is_kw("if") {
            self.i += 1;
            self.want("(");
            let c = self.assign_expr();
            self.want(")");
            let then = Box::new(self.stmt_or_block(loop_ok));
            let els = if self.is_kw("else") {
                self.i += 1;
                Some(Box::new(self.stmt_or_block(loop_ok)))
            } else {
                None
            };
            return St::If(c, then, els);
        }
        if self.is_kw("while") {
            self.i += 1;
            self.want("(");
            let c = self.assign_expr();
            self.want(")");
            let body = Box::new(self.stmt_or_block(true));
            return St::While(c, body);
        }
        if self.is_kw("for") {
            self.i += 1;
            self.want("(");
            let init: St = if self.eat(";") {
                St::Empty
            } else if self.at_type() {
                let b = self.type_base();
                let d = self.decl_one(b);
                self.want(";");
                St::Decl(d)
            } else {
                let e = self.assign_expr();
                self.want(";");
                St::Expr(e)
            };
            let cond = if self.at_pun(";") { None } else { Some(self.assign_expr()) };
            self.want(";");
            let post = if self.at_pun(")") { None } else { Some(self.assign_expr()) };
            self.want(")");
            let body = Box::new(self.stmt_or_block(true));
            return St::For(Box::new(init), cond, post, body);
        }
        if self.is_kw("switch") {
            return self.switch(ln);
        }
        if self.is_kw("goto") {
            self.i += 1;
            let name = self.ident();
            self.want(";");
            return St::Goto(name);
        }
        if matches!(self.peek().k, Tok::Idx(_)) && self.pun_at(1, ":") {
            let name = self.ident();
            self.i += 1;
            return St::Label(name);
        }
        if let Tok::Ch(v) = self.peek().k {
            // 'ab'; and '' var; are sent to PutChars.
            if v == 0 || self.pun_at(1, ";") {
                self.i += 1;
                let out = if v == 0 {
                    vec![St::Expr(Expr::Call("Putc".into(), vec![self.assign_expr()]))]
                } else {
                    v.to_le_bytes()
                        .iter()
                        .take_while(|&&c| c != 0)
                        .map(|&c| St::Expr(Expr::Call("Putc".into(), vec![Expr::Lit(c as u64)])))
                        .collect()
                };
                self.want(";");
                return St::Blk(out);
            }
        }
        if let Tok::S(bs) = self.peek().k.clone() {
            // "fmt",a,b;  and  "" fmt_var,a,b;
            self.i += 1;
            let mut args = Vec::new();
            if bs.len() == 1 && !self.at_pun(";") && !self.at_pun(",") {
                args.push(self.assign_expr());
            } else {
                args.push(Expr::Str(self.intern(bs)));
            }
            while self.eat(",") {
                args.push(self.assign_expr());
            }
            self.want(";");
            return St::Expr(Expr::Call("Print".into(), args));
        }
        if self.is_kw("return") {
            self.i += 1;
            let e = if self.at_pun(";") { None } else { Some(self.assign_expr()) };
            self.want(";");
            return St::Ret(e);
        }
        if self.is_kw("break") {
            self.i += 1;
            self.want(";");
            if !loop_ok {
                fail("break outside of a loop", ln);
            }
            return St::Brk;
        }
        if self.is_kw("continue") {
            self.i += 1;
            self.want(";");
            if !loop_ok {
                fail("continue outside of a loop", ln);
            }
            return St::Cont;
        }
        let e = self.assign_expr();
        self.want(";");
        St::Expr(e)
    }

    // ---- expressions ----

    fn postfix(&mut self) -> Expr {
        let mut e = self.primary();
        loop {
            if self.at_pun("(") && self.type_at(1) {
                self.i += 1;
                let b = self.type_base();
                let mut ptr = false;
                while self.eat("*") {
                    ptr = true;
                }
                self.want(")");
                e = Expr::Cast(if ptr { Ty::P(b) } else { Ty::B(b) }, Box::new(e));
            } else if self.at_pun("[") {
                self.i += 1;
                let ix = self.assign_expr();
                self.want("]");
                e = Expr::Index(Box::new(e), Box::new(ix));
            } else if self.at_pun("++") {
                self.i += 1;
                e = Expr::Inc(Box::new(e), 1);
            } else if self.at_pun("--") {
                self.i += 1;
                e = Expr::Inc(Box::new(e), -1);
            } else if self.at_pun("->") || self.at_pun(".") {
                fail("structs not supported", self.peek().ln);
            } else {
                break;
            }
        }
        e
    }

    fn primary(&mut self) -> Expr {
        match self.peek().k.clone() {
            Tok::N(v) => {
                self.i += 1;
                Expr::Lit(v)
            }
            Tok::Ch(v) => {
                self.i += 1;
                Expr::Lit(v)
            }
            Tok::S(bs) => {
                self.i += 1;
                let id = self.intern(bs);
                Expr::Str(id)
            }
            Tok::P(x) if x == "(" => {
                self.i += 1;
                let e = self.assign_expr();
                self.want(")");
                e
            }
            Tok::Idx(name) => {
                self.i += 1;
                if self.at_pun("(") && !self.type_at(1) {
                    self.i += 1;
                    let mut args = Vec::new();
                    if !self.at_pun(")") {
                        loop {
                            let skip = self.at_pun(",") || self.at_pun(")");
                            args.push(if skip { Expr::Skip } else { self.assign_expr() });
                            if !self.eat(",") {
                                break;
                            }
                        }
                    }
                    self.want(")");
                    Expr::Call(name, args)
                } else {
                    Expr::Id(name)
                }
            }
            t => fail(&format!("unexpected {t:?} in expression"), self.peek().ln),
        }
    }

    fn unary(&mut self) -> Expr {
        match self.peek().k.clone() {
            Tok::P(x) if x == "(" => {
                if self.type_at(1) {
                    fail("HolyC casts are postfix: write x(U8*), not (U8*)x", self.peek().ln);
                }
                // parenthesised expression; postfix ops may follow it
                self.postfix()
            }
            Tok::P(x) if x == "++" || x == "--" => {
                self.i += 1;
                let op = if x == "++" { "+=" } else { "-=" };
                Expr::Asg(Some(op.into()), Box::new(self.unary()), Box::new(Expr::Lit(1)))
            }
            Tok::P(x) if x == "&" => {
                self.i += 1;
                Expr::Addr(Box::new(self.unary()))
            }
            Tok::P(x) if x == "-" => {
                self.i += 1;
                Expr::Neg(Box::new(self.unary()))
            }
            Tok::P(x) if x == "!" => {
                self.i += 1;
                Expr::Not(Box::new(self.unary()))
            }
            Tok::P(x) if x == "~" => {
                self.i += 1;
                Expr::Inv(Box::new(self.unary()))
            }
            Tok::P(x) if x == "*" => {
                self.i += 1;
                Expr::Deref(Box::new(self.unary()))
            }
            Tok::P(x) if x == "+" => {
                self.i += 1;
                self.unary()
            }
            _ => self.postfix(),
        }
    }

    fn bin_expr(&mut self, min_bp: u8) -> Expr {
        let mut lhs = self.unary();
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
            let rhs = self.bin_expr(bp + 1);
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
        lhs
    }

    fn assign_expr(&mut self) -> Expr {
        let lhs = self.bin_expr(0);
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
            return lhs;
        }
        self.i += 1;
        let rhs = self.assign_expr();
        Expr::Asg(op, Box::new(lhs), Box::new(rhs))
    }

    fn program(&mut self, fname: &str) {
        let mut top = Vec::new();
        let mut has_code = false;
        while self.i < self.ts.len() {
            let ln = self.peek().ln;
            if !self.at_type() {
                // Code outside functions runs at start-up, in order.
                top.push(self.statement(false));
                has_code = true;
                continue;
            }
            let b = self.type_base();
            let mut ptr = false;
            while self.eat("*") {
                ptr = true;
            }
            let name = self.ident();
            if self.at_pun("(") {
                // function definition
                if b == B::Void && ptr {
                    fail("U0* return type not supported", ln);
                }
                self.i += 1;
                let mut params = Vec::new();
                if !self.at_pun(")") {
                    loop {
                        let pb = self.type_base();
                        let mut pptr = false;
                        while self.eat("*") {
                            pptr = true;
                        }
                        let pname = self.ident();
                        let dft = if self.eat("=") { Some(self.assign_expr()) } else { None };
                        params.push((pname, if pptr { Ty::P(pb) } else { Ty::B(pb) }, dft));
                        if !self.eat(",") {
                            break;
                        }
                        if self.at_pun(")") {
                            break;
                        }
                    }
                }
                self.want(")");
                self.want("{");
                let mut body = Vec::new();
                self.block_body(&mut body, false);
                self.want("}");
                self.fns.push(FnDef { name: name.clone(), ret: b, line: ln, params, body });
            } else {
                // global declaration
                let mut d = self.global_declarator(&name, b, ptr, ln);
                self.globals.push(d);
                while self.eat(",") {
                    let gln = self.peek().ln;
                    let _ = gln;
                    let mut gptr = false;
                    while self.eat("*") {
                        gptr = true;
                    }
                    let gname = self.ident();
                    d = self.global_declarator(&gname, b, gptr, ln);
                    self.globals.push(d);
                }
                self.want(";");
            }
        }
        for g in &mut self.globals {
            let constant = |e: &Expr| matches!(e, Expr::Str(_)) || const_val(e).is_some();
            if g.init.as_ref().is_some_and(|e| !constant(e)) {
                let init = g.init.take().unwrap();
                let target = Box::new(Expr::Id(g.name.clone()));
                top.insert(0, St::Expr(Expr::Asg(None, target, Box::new(init))));
            }
        }
        if !top.is_empty() {
            if !has_code && self.fns.iter().any(|f| f.name == "Main") {
                top.push(St::Ret(Some(Expr::Call("Main".into(), vec![]))));
            }
            self.fns.push(FnDef { name: TOP.into(), ret: B::I64, line: 1, params: vec![], body: top });
        }
        if self.fns.is_empty() {
            fail(&format!("{fname}: nothing to run"), 1);
        }
    }

    fn global_declarator(&mut self, name: &str, base: B, ptr: bool, line: u32) -> Global {
        let mut elems = 0u64;
        if self.eat("[") {
            elems = self.const_expr();
            self.want("]");
        }
        let mut init = None;
        if self.eat("=") {
            init = Some(self.assign_expr());
        }
        Global {
            name: name.to_string(),
            ty: if ptr { Ty::P(base) } else { Ty::B(base) },
            elems,
            init,
            line,
        }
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
    Label { at: u32, end: u32, lbl: u32 },       // rel32 field at `at..at+4`, instr ends at `end`
    CallFn { at: u32, end: u32, idx: usize },    // E8 rel32 call to internal fn
    Abs { at: u32, addr: Abs },                  // 8-byte movabs imm64 (address of data)
}

enum Abs {
    Str(u32),  // string id
    Glob(usize), // global index
}

struct Slot {
    ty: Ty,
    elems: u64, // 0 => scalar
    off: i64,   // negative: bytes from rbp to slot start
}

struct Cg {
    code: Vec<u8>,
    foff: Vec<u64>, // fn index -> code offset (set when the fn is emitted)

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

fn count_ast_nodes(stmts: &[St]) -> usize {
    let mut n = 0;
    for s in stmts {
        n += 1;
        match s {
            St::Blk(v) | St::Switch(_, _, _, v) => n += count_ast_nodes(v),
            St::If(_, t, e) => {
                n += count_ast_nodes(std::slice::from_ref(t));
                if let Some(e) = e {
                    n += count_ast_nodes(std::slice::from_ref(e));
                }
            }
            St::While(_, b) => n += count_ast_nodes(std::slice::from_ref(b)),
            St::For(init, _, _, b) => {
                n += count_ast_nodes(std::slice::from_ref(init));
                n += count_ast_nodes(std::slice::from_ref(b));
            }
            _ => {}
        }
    }
    n
}

impl Cg {
    fn new(
        fns: Vec<FnDef>,
        globals: Vec<Global>,
        strings: Vec<Vec<u8>>,
        api: HashMap<String, u64>,
    ) -> Self {
        let mut fmap = HashMap::new();
        for (i, f) in fns.iter().enumerate() {
            if f.params.len() > 6 {
                fail(&format!("fn `{}` has {} params; max 6", f.name, f.params.len()), f.line);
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
                fail(&format!("duplicate global `{}`", g.name), g.line);
            }
        }
        // Rough estimate: each function needs prologue+epilogue (~30 bytes)
        // plus ~12 bytes per statement/expression node. Reserve up front to
        // avoid reallocations during emission.
        let mut est_code = 0u64;
        for f in &fns {
            est_code += 32; // prologue + epilogue
            est_code += count_ast_nodes(&f.body) as u64 * 12;
        }
        let est_code = (est_code as usize).max(256).min(1 << 20);

        Cg {
            code: Vec::with_capacity(est_code),
            foff: Vec::new(),
            fns,
            fmap,
            api,
            api_bare,
            api_statics,
            lmap: HashMap::new(),
            slot_next: -8,
            frame: 0,
            push_n: 0,
            line: 0,
            globals,
            gmap,
            strings,
            fixes: Vec::new(),
            labels: HashMap::new(),
            next_label: 1,
            gotos: HashMap::new(),
            placed: Vec::new(),
            case_labels: Vec::new(),
        }
    }

    fn le(&mut self, lbl: u32) {
        // Current position becomes the target of `lbl`.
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

    /// Truncate / extend rax to a cast's width.
    fn narrow(&mut self, ty: Ty) {
        match ty {
            Ty::B(B::U8) => self.bs(&[0x0F, 0xB6, 0xC0]),
            Ty::B(B::I8) => self.bs(&[0x48, 0x0F, 0xBE, 0xC0]),
            Ty::B(B::U16) => self.bs(&[0x0F, 0xB7, 0xC0]),
            Ty::B(B::I16) => self.bs(&[0x48, 0x0F, 0xBF, 0xC0]),
            Ty::B(B::U32) => self.bs(&[0x89, 0xC0]),
            Ty::B(B::I32) => self.bs(&[0x48, 0x63, 0xC0]),
            _ => {}
        }
    }

    fn unsigned(t: Ty) -> bool {
        t.is_ptr() || t.base() == B::U64
    }

    fn movabs(&mut self, v: u64) {
        self.bs(&[0x48, 0xB8]);
        self.imm64(v);
    }

    // ---- label-aware control flow for internal calls ----

    fn sub_rsp_imm(&mut self, v: i32) {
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
        self.bs(&[0x48, 0x8D, 0x85]); // lea rax, [rbp+disp32]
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

    fn test_rax(&mut self) {
        self.bs(&[0x48, 0x85, 0xC0]);
    }
    fn xchg(&mut self) {
        self.bs(&[0x48, 0x91]); // xchg rax, rcx
    }
    fn mov_rcx_rax(&mut self) {
        self.bs(&[0x48, 0x89, 0xC1]);
    }
    fn mov_rdx_rcx(&mut self) {
        self.bs(&[0x48, 0x89, 0xCA]);
    }
    fn mov_rax_rdx(&mut self) {
        self.bs(&[0x48, 0x89, 0xD0]);
    }
    fn shl_rax(&mut self, k: u8) {
        self.bs(&[0x48, 0xC1, 0xE0, k]);
    }
    fn add_rax_imm(&mut self, v: i64) {
        if (-128..=127).contains(&v) {
            self.bs(&[0x48, 0x83, 0xC0, v as u8]);
        } else {
            self.bs(&[0x48, 0x81, 0xC0]);
            self.r32(v as i32);
        }
    }

    /// XOR a register with itself (self-zeroing). Set `ex` for r8/r9: both
    /// the reg and rm fields extend, so REX = W|R|B = 0x4D.
    fn zero_reg(&mut self, bits: u8, ex: bool) {
        let rex = if ex { 0x4D } else { 0x48 };
        self.bs(&[rex, 0x31, 0xC0 | (bits << 3) | bits]);
    }

    // ---- memory ops ----

    /// mov rax ← [rbp+disp32] (sizes/sign per ty).
    fn load_local(&mut self, off: i64, ty: Ty) {
        let signed = ty.base().signed();
        match (load_shape(ty), signed) {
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

    /// mov [rbp+disp32] ← rax.
    fn store_local(&mut self, off: i64, ty: Ty) {
        match ty.bytes() {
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

    /// mov rax ← [base], base = 1(rcx) | 2(rdx)
    fn load_ptr(&mut self, base: u8, ty: Ty) {
        debug_assert!(base == 1 || base == 2);
        match load_shape(ty) {
            1 => {
                if ty.base().signed() {
                    self.bs(&[0x48, 0x0F, 0xBE, base]); // movsx rax, byte
                } else {
                    self.bs(&[0x48, 0x0F, 0xB6, base]); // movzx rax, byte
                }
            }
            2 => {
                if ty.base().signed() {
                    self.bs(&[0x48, 0x0F, 0xBF, base]); // movsx rax, word
                } else {
                    self.bs(&[0x48, 0x0F, 0xB7, base]); // movzx rax, word
                }
            }
            4 => {
                if ty.base().signed() {
                    self.bs(&[0x48, 0x63, base]); // movsxd rax, dword
                } else {
                    self.bs(&[0x8B, base]); // mov eax, [base] zero-extends
                }
            }
            _ => {
                self.bs(&[0x48, 0x8B, base]);
            }
        }
    }

    /// mov [base] ← rax, base = 1(rcx) | 2(rdx)
    fn store_ptr(&mut self, base: u8, ty: Ty) {
        debug_assert!(base == 1 || base == 2);
        match ty.bytes() {
            1 => self.bs(&[0x88, base]),
            2 => self.bs(&[0x66, 0x89, base]),
            4 => self.bs(&[0x89, base]),
            _ => self.bs(&[0x48, 0x89, base]),
        }
    }

    /// lhs in rcx, rhs in rax → result rax. All widths 64-bit.
    fn apply_bin(&mut self, op: &str, uns: bool) {
        match op {
            "`" => self.bs(&[
                0x48, 0x89, 0xC2, // mov rdx, rax (exponent)
                0xB8, 1, 0, 0, 0, // mov eax, 1
                0x48, 0x85, 0xD2, 0x7E, 0x09, // while rdx > 0
                0x48, 0x0F, 0xAF, 0xC1, // imul rax, rcx
                0x48, 0xFF, 0xCA, 0xEB, 0xF2, // dec rdx; loop
            ]),
            "^^" => self.bs(&[
                0x48, 0x85, 0xC9, 0x0F, 0x95, 0xC1, // cl = rcx != 0
                0x48, 0x85, 0xC0, 0x0F, 0x95, 0xC0, // al = rax != 0
                0x30, 0xC8, 0x48, 0x0F, 0xB6, 0xC0,
            ]),
            "+" => self.bs(&[0x48, 0x01, 0xC8]),
            "-" => {
                self.xchg();
                self.bs(&[0x48, 0x29, 0xC8]);
            }
            // imul r64, r/m64 (0F AF /r) takes its DESTINATION in the reg
            // field, so reg=000/rm=001 = imul rax, rcx. 0xC8 would compute
            // imul rcx, rax and leave the RHS in rax — every `*` then
            // evaluated to its right operand.
            "*" => self.bs(&[0x48, 0x0F, 0xAF, 0xC1]),
            "&" => self.bs(&[0x48, 0x21, 0xC8]),
            "|" => self.bs(&[0x48, 0x09, 0xC8]),
            "^" => self.bs(&[0x48, 0x31, 0xC8]),
            "<<" => {
                self.xchg();
                self.bs(&[0x48, 0xD3, 0xE0]); // shl rax, cl
            }
            ">>" => {
                self.xchg();
                self.bs(&[0x48, 0xD3, if uns { 0xE8 } else { 0xF8 }]); // shr / sar
            }
            "/" | "%" => {
                self.xchg();
                if uns {
                    self.bs(&[0x48, 0x31, 0xD2, 0x48, 0xF7, 0xF1]); // div rcx
                } else {
                    self.bs(&[0x48, 0x99, 0x48, 0xF7, 0xF9]); // cqo; idiv rcx
                }
                if op == "%" {
                    self.mov_rax_rdx();
                }
            }
            "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                self.xchg();
                self.bs(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
                let cc: u8 = match op {
                    "==" => 0x94,
                    "!=" => 0x95,
                    "<" => if uns { 0x92 } else { 0x9C },
                    "<=" => if uns { 0x96 } else { 0x9E },
                    ">" => if uns { 0x97 } else { 0x9F },
                    _ => if uns { 0x93 } else { 0x9D },
                };
                self.bs(&[0x0F, cc, 0xC0]); // setcc al
                self.bs(&[0x48, 0x0F, 0xB6, 0xC0]); // movzx rax, al
            }
            other => fail(&format!("internal: bad op {other}"), self.line),
        }
    }

    // ---- types ----

    fn ety(&self, e: &Expr) -> Ty {
        match e {
            Expr::Lit(_) | Expr::Not(_) | Expr::Log(..) | Expr::Chain(..) | Expr::Skip => Ty::B(B::I64),
            Expr::Neg(x) | Expr::Inv(x) => self.ety(x),
            Expr::Addr(x) => Ty::P(self.ety(x).base()),
            Expr::Bin(op, l, r) => {
                let (a, b) = (self.ety(l), self.ety(r));
                match op.as_str() {
                    "==" | "!=" | "<" | "<=" | ">" | ">=" | "^^" => Ty::B(B::I64),
                    "-" if a.is_ptr() && b.is_ptr() => Ty::B(B::I64),
                    "+" | "-" if a.is_ptr() => a,
                    "+" if b.is_ptr() => b,
                    _ if Self::unsigned(a) || Self::unsigned(b) => Ty::B(B::U64),
                    _ => Ty::B(B::I64),
                }
            }
            Expr::Str(_) => Ty::P(B::U8),
            Expr::Cast(t, _) => *t,
            Expr::Id(name) => {
                if let Some(slot) = self.lmap.get(name) {
                    if slot.elems > 0 {
                        Ty::P(slot.ty.base())
                    } else {
                        slot.ty
                    }
                } else if let Some(&g) = self.gmap.get(name) {
                    let g = &self.globals[g];
                    if g.elems > 0 {
                        Ty::P(g.ty.base())
                    } else {
                        g.ty
                    }
                } else if let Some((_, 8)) = self.api_statics.get(name) {
                    Ty::P(B::U8) // FBADDR is a pointer
                } else if self.api_statics.contains_key(name) {
                    Ty::B(B::U32)
                } else {
                    Ty::B(B::I64)
                }
            }
            Expr::Call(name, _) => {
                if let Some(&fi) = self.fmap.get(name) {
                    Ty::B(self.fns[fi].ret)
                } else {
                    Ty::B(B::I64)
                }
            }
            Expr::Deref(x) => {
                let t = self.ety(x);
                if t.is_ptr() {
                    Ty::B(t.base())
                } else {
                    Ty::B(B::U64)
                }
            }
            Expr::Index(a, _) => {
                let t = self.ety(a);
                if t.is_ptr() {
                    Ty::B(t.base())
                } else {
                    Ty::B(B::U64)
                }
            }
            Expr::Asg(_, l, _) => self.ety(l),
            Expr::Inc(x, _) => self.ety(x),
        }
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

    fn emit_call(&mut self, name: &str, args: &[Expr]) {
        let res = self.resolve_call(name).unwrap_or_else(|| {
            fail(
                &format!("unknown function `{name}` (not defined here and not a kernel API)"),
                self.line,
            )
        });

        let args: Vec<Expr> = if let Res::Fn(fi) = res {
            let params = &self.fns[fi].params;
            if args.len() > params.len() {
                fail(&format!("`{name}` takes {} args, got {}", params.len(), args.len()), self.line);
            }
            (0..params.len())
                .map(|k| match args.get(k) {
                    Some(a) if !matches!(a, Expr::Skip) => a.clone(),
                    _ => params[k].2.clone().unwrap_or_else(|| {
                        fail(&format!("`{name}`: missing argument {}", k + 1), self.line)
                    }),
                })
                .collect()
        } else {
            args.to_vec()
        };
        let n = args.len();
        if n > 6 {
            fail(&format!("`{name}` takes at most 6 args"), self.line);
        }
        for a in &args {
            self.eval(a);
            self.push_rax();
        }
        let odd = self.push_n % 2 == 1;
        if odd {
            self.sub_rsp_imm(8); // align down: rsp%16==0 for the call
        }
        // arg k (0-based) sits at [rsp + 8*(n-1-k) + pad]
        let pad = if odd { 8 } else { 0 };
        for k in 0..n {
            let disp = (8 * (n - 1 - k)) as i64 + pad;
            let (rex, rb) = arg_reg(k);
            self.bs(&[rex, 0x8B, 0x40 | (rb << 3) | 0x04, 0x24]);
            self.b(disp as u8);
        }
        // zero arg regs the caller doesn't supply (TempleOS-style determinism).
        for r in n..6 {
            let (_, rb) = arg_reg(r);
            self.zero_reg(rb, r >= 4); // r8/r9 need the REX.R|B form
        }
        match res {
            Res::Fn(fi) => self.call_fn(fi),
            Res::Api(a) => self.call_api(a),
        }
        // release args (+ the alignment pad if we added one). The counter
        // must forget the n arg pushes too, or its parity skews by n mod 2
        // per call and every later call site lands 8 bytes off — which is
        // exactly how an SSE prologue (#GP) dies QEMU-side.
        let rel = 8 * n as i32 + if odd { 8 } else { 0 };
        self.add_rsp_imm(rel);
        if self.push_n < n as u64 {
            fail(
                &format!(
                    "internal: releasing {} arg pushes with push_n={} ({})",
                    n, self.push_n, name
                ),
                self.line,
            );
        }
        self.push_n -= n as u64;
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

    fn slot_alloc(&mut self, name: &str, ty: Ty, elems: u64) -> i64 {
        let size = if elems == 0 { 8u64 } else { elems * ty.bytes() };
        let pad = (size + 7) & !7;
        self.slot_next -= pad as i64;
        let off = self.slot_next;
        self.lmap.insert(name.to_string(), Slot { ty, elems, off });
        off
    }

    fn collect_locals(&mut self, stmts: &[St]) {
        for s in stmts {
            match s {
                St::Decl(d) => {
                    self.slot_alloc(&d.name, d.ty, d.elems);
                }
                St::Blk(v) | St::Switch(_, _, _, v) => self.collect_locals(v),
                St::If(_, t, e) => {
                    self.collect_locals(std::slice::from_ref(t));
                    if let Some(e) = e {
                        self.collect_locals(std::slice::from_ref(e));
                    }
                }
                St::While(_, b) => self.collect_locals(std::slice::from_ref(b)),
                St::For(init, _, _, b) => {
                    self.collect_locals(std::slice::from_ref(init));
                    self.collect_locals(std::slice::from_ref(b));
                }
                _ => {}
            }
        }
    }

    // ---- prologue/epilogue ----

    fn epilogue(&mut self) {
        // mov rsp, rbp ; pop rbp ; ret
        self.bs(&[0x48, 0x89, 0xEC]);
        self.b(0x5D);
        self.b(0xC3);
    }

    fn emit_fn(&mut self, fi: usize) {
        let f = self.fns[fi].clone();
        self.foff.push(self.code.len() as u64);
        self.frame = 0;
        self.push_n = 0;
        self.lmap.clear();
        self.slot_next = -48; // slots start below the 48-byte arg save area
        self.line = f.line;

        // Slot all locals first so the frame size is fixed before emitting.
        self.collect_locals(&f.body);
        for (pname, pty, _) in &f.params {
            self.slot_alloc(pname, *pty, 0);
        }
        let slots = ((self.slot_next.abs() as u64) + 15) & !15;
        self.frame = 48 + slots; // 48-byte arg save area + slot region
        if self.frame > 0x100_000 {
            fail(&format!("fn `{}` local frame too large ({})", f.name, f.line), f.line);
        }

        // Prologue. Layout below rbp: [rsp..rsp+48) saves the six arg
        // registers, [rsp+48..rsp+48+slots) are the value slots.
        //
        // The zeroing pass (`rep stosb`) clobbers rdi and rcx, so params are
        // stashed with MOVs (not pushes) BEFORE it runs and copied from the
        // save area afterwards. push_n stays 0 through the prologue, so the
        // call-site parity math is unaffected.
        self.b(0x55); // push rbp
        self.bs(&[0x48, 0x89, 0xE5]); // mov rbp, rsp
        self.bs(&[0x48, 0x81, 0xEC]); // sub rsp, imm32
        self.r32(self.frame as i32);
        // save arg regs: mov [rsp+8k], argreg_k   (mod=01 disp8, rm=SIB)
        let save: [&[u8]; 6] = [
            &[0x48, 0x89, 0x7C, 0x24], // rdi:  reg=111, SIB
            &[0x48, 0x89, 0x74, 0x24], // rsi:  reg=110
            &[0x48, 0x89, 0x54, 0x24], // rdx:  reg=010
            &[0x48, 0x89, 0x4C, 0x24], // rcx:  reg=001
            &[0x4C, 0x89, 0x44, 0x24], // r8:   reg=000, REX.R
            &[0x4C, 0x89, 0x4C, 0x24], // r9:   reg=001, REX.R
        ];
        for (k, enc) in save.iter().enumerate() {
            self.bs(enc);
            self.b((8 * k) as u8);
        }
        // zero the slot region: lea rdi,[rsp+48] ; mov ecx,slots ; rep stosb
        if slots > 0 {
            self.bs(&[0x48, 0x8D, 0xBC, 0x24]); // lea rdi, [rsp+disp32]
            self.r32(48);
            self.bs(&[0x48, 0x31, 0xC0]); // xor rax, rax
            self.bs(&[0xFC]); // cld
            self.bs(&[0xB9]); // mov ecx, imm32
            self.r32(slots as i32);
            self.bs(&[0xF3, 0xAA]); // rep stosb
        }
        // copy params from the save area into their zeroed slots
        for (k, (pname, _, _)) in f.params.iter().enumerate() {
            let Some(off) = self.lmap.get(pname).map(|s| s.off) else {
                fail(&format!("param slot missing: {pname}"), f.line);
            };
            // mov rax, [rsp + 8*k]
            self.bs(&[0x48, 0x8B, 0x44, 0x24, (8 * k) as u8]);
            // mov [rbp+off], rax
            self.bs(&[0x48, 0x89, 0x85]);
            self.r32(off as i32);
        }

        self.gotos.clear();
        self.placed.clear();
        // body
        for s in &f.body {
            self.emit_stmt(s, None, None);
        }
        if let Some(name) = self.gotos.keys().find(|k| !self.placed.contains(k)) {
            fail(&format!("goto to missing label `{name}`"), f.line);
        }
        // implicit return
        self.bs(&[0x48, 0x31, 0xC0]); // xor rax, rax
        self.epilogue();
    }

    // ---- statements ----

    fn emit_stmt(&mut self, s: &St, brk: Option<u32>, cnt: Option<u32>) {
        match s {
            St::Empty => {}
            St::Expr(e) => self.eval(e),
            St::Decl(d) => {
                if let Some(init) = &d.init {
                    let Some(off) = self.lmap.get(&d.name).map(|s| s.off) else {
                        fail(&format!("deployed unknown local `{}`", d.name), self.line);
                    };
                    self.eval(init);
                    self.store_local(off, d.ty);
                }
            }
            St::Blk(v) => {
                for x in v {
                    self.emit_stmt(x, brk, cnt);
                }
            }
            St::If(c, t, e) => {
                self.eval(c);
                self.test_rax();
                let lelse = self.lab();
                self.jcc32(0x4, lelse); // je
                self.emit_stmt(t, brk, cnt);
                if let Some(els) = e {
                    let lend = self.lab();
                    self.jmp32(lend);
                    self.le(lelse);
                    self.emit_stmt(els, brk, cnt);
                    self.le(lend);
                } else {
                    self.le(lelse);
                }
            }
            St::While(c, body) => {
                let ltop = self.lab();
                let lend = self.lab();
                self.le(ltop);
                self.eval(c);
                self.test_rax();
                self.jcc32(0x4, lend);
                self.emit_stmt(body, Some(lend), Some(ltop));
                self.jmp32(ltop);
                self.le(lend);
            }
            St::For(init, cond, post, body) => {
                self.emit_stmt(init, brk, cnt);
                let ltop = self.lab();
                let lcont = self.lab();
                let lend = self.lab();
                self.le(ltop);
                if let Some(c) = cond {
                    self.eval(c);
                    self.test_rax();
                    self.jcc32(0x4, lend);
                }
                self.emit_stmt(body, Some(lend), Some(lcont));
                self.le(lcont);
                if let Some(p) = post {
                    self.eval(p);
                }
                self.jmp32(ltop);
                self.le(lend);
            }
            St::Ret(e) => {
                if let Some(e) = e {
                    self.eval(e);
                }
                self.epilogue();
            }
            St::Brk => {
                let t = brk.unwrap_or_else(|| fail("break outside loop", self.line));
                self.jmp32(t);
            }
            St::Goto(name) => {
                let l = self.goto_label(name);
                self.jmp32(l);
            }
            St::Label(name) => {
                if self.placed.contains(name) {
                    fail(&format!("duplicate label `{name}`"), self.line);
                }
                let l = self.goto_label(name);
                self.le(l);
                self.placed.push(name.clone());
            }
            St::Case(k) => {
                let l = self.case_labels[*k];
                self.le(l);
            }
            St::Switch(var, cases, default, body) => {
                let count = cases.len() + default.is_some() as usize;
                let labels: Vec<u32> = (0..count).map(|_| self.lab()).collect();
                let end = self.lab();
                let value = Box::new(Expr::Id(var.clone()));
                for &(lo, hi, k) in cases {
                    let cmp = |op: &str, v: i64| {
                        Box::new(Expr::Bin(op.into(), value.clone(), Box::new(Expr::Lit(v as u64))))
                    };
                    self.eval(&Expr::Log(true, cmp(">=", lo), cmp("<=", hi)));
                    self.test_rax();
                    self.jcc32(0x5, labels[k]);
                }
                self.jmp32(default.map_or(end, |k| labels[k]));
                let outer = std::mem::replace(&mut self.case_labels, labels);
                for x in body {
                    self.emit_stmt(x, Some(end), cnt);
                }
                self.case_labels = outer;
                self.le(end);
            }
            St::Cont => {
                let t = cnt.unwrap_or_else(|| fail("continue outside loop", self.line));
                self.jmp32(t);
            }
        }
    }

    // ---- expressions ----

    /// Leaves value in rax. Stack balanced except pushes made directly.
    fn eval(&mut self, e: &Expr) {
        // Debug invariant: a complete expression must not leak stack pushes.
        // Even WITH the parity pad, the *count* must return to its entry
        // value, otherwise the frame slowly skews and call sites misalign.
        let pn0 = self.push_n;
        let ev = self.emit_eval(e);
        if self.push_n != pn0 {
            self.push_n = pn0;
            fail(
                "internal: expression leaked stack pushes (push_n imbalance)",
                self.line,
            );
        }
        let _ = ev;
    }

    fn emit_eval(&mut self, e: &Expr) {
        match e {
            Expr::Lit(v) => self.movabs(*v),
            Expr::Str(id) => self.movabs_str(*id),
            Expr::Id(name) => {
                let this = name.clone();
                if let Some(slot) = self.lmap.get(&this) {
                    let (ty, elems, off) = (slot.ty, slot.elems, slot.off);
                    if elems > 0 {
                        self.lea_local(off); // arrays decompose to their address
                    } else {
                        self.load_local(off, ty);
                    }
                } else if let Some(&g) = self.gmap.get(&this) {
                    if self.globals[g].elems > 0 {
                        self.movabs_g(g); // decayed array address
                    } else {
                        let ty = self.globals[g].ty;
                        self.movabs_g(g);
                        self.mov_rcx_rax();
                        self.load_ptr(1, ty);
                    }
                } else if let Some(&(addr, bytes)) = self.api_statics.get(&this) {
                    self.bs(&[0x48, 0xB8]);
                    self.imm64(addr); // direct load address, no fixup needed
                    if bytes == 8 {
                        self.mov_rcx_rax();
                        self.load_ptr(1, Ty::B(B::U64));
                    } else {
                        self.mov_rcx_rax();
                        self.load_ptr(1, Ty::B(B::U32));
                    }
                } else if self.resolve_call(&this).is_some() {
                    // Bare API name used as an expression (`key = Key;`) is a
                    // zero-argument call, HolyC-style.
                    self.emit_call(&this, &[]);
                } else {
                    let ln = self.line;
                    fail(&format!("unknown identifier `{this}`"), ln);
                }
            }
            Expr::Call(n, args) => {
                let name = n.clone();
                self.emit_call(&name, args);
            }
            Expr::Cast(t, x) => {
                self.eval(x);
                self.narrow(*t);
            }
            Expr::Skip => fail("omitted arguments only work on functions with defaults", self.line),
            Expr::Addr(x) => match x.as_ref() {
                Expr::Id(name) => {
                    if let Some(off) = self.lmap.get(name).map(|s| s.off) {
                        self.lea_local(off);
                    } else if let Some(&g) = self.gmap.get(name) {
                        self.movabs_g(g);
                    } else {
                        fail(&format!("cannot take the address of `{name}`"), self.line);
                    }
                }
                Expr::Deref(p) => self.eval(p),
                Expr::Index(a, i) => {
                    let at = self.ety(a);
                    if !at.is_ptr() {
                        fail("cannot index a non-pointer", self.line);
                    }
                    self.eval(&Expr::Bin("+".into(), a.clone(), i.clone()));
                }
                _ => fail("cannot take the address of this expression", self.line),
            },
            Expr::Chain(first, links) => {
                let (no, end) = (self.lab(), self.lab());
                let mut lt = self.ety(first);
                self.eval(first);
                self.push_rax();
                for (op, x) in links {
                    let rt = self.ety(x);
                    self.eval(x);
                    self.pop_rcx(); // previous operand
                    self.push_rax(); // evaluated once, reused by the next link
                    self.apply_bin(op, Self::unsigned(lt) || Self::unsigned(rt));
                    self.test_rax();
                    self.jcc32(0x4, no);
                    lt = rt;
                }
                self.pop_rcx();
                self.movabs(1);
                self.jmp32(end);
                self.le(no);
                self.b(0x59); // pop rcx (same slot as above, other path)
                self.movabs(0);
                self.le(end);
            }
            Expr::Neg(x) => {
                if let Expr::Lit(v) = x.as_ref() {
                    self.movabs((*v as i64).wrapping_neg() as u64);
                    return;
                }
                self.eval(x);
                self.bs(&[0x48, 0xF7, 0xD8]); // neg rax
            }
            Expr::Not(x) => {
                if let Expr::Lit(v) = x.as_ref() {
                    self.movabs(((*v) == 0) as u64);
                    return;
                }
                self.eval(x);
                self.test_rax();
                self.bs(&[0x0F, 0x94, 0xC0]); // sete al
                self.bs(&[0x48, 0x0F, 0xB6, 0xC0]); // movzx rax, al
            }
            Expr::Inv(x) => {
                if let Expr::Lit(v) = x.as_ref() {
                    self.movabs(!v);
                    return;
                }
                self.eval(x);
                self.bs(&[0x48, 0xF7, 0xD0]); // not rax
            }
            Expr::Deref(x) => {
                let t = self.ety(x);
                self.eval(x);
                self.mov_rcx_rax();
                let elem = if t.is_ptr() { t.base() } else { B::U64 };
                self.load_ptr(1, Ty::B(elem));
            }
            Expr::Index(a, i) => {
                let at = self.ety(a);
                let esz = if at.is_ptr() { at.base().size() } else { 1 };
                self.eval(a);
                self.push_rax();
                self.eval(i);
                self.scale_rax(esz);
                self.pop_rcx();
                self.bs(&[0x48, 0x01, 0xC8]); // add rax, rcx
                self.mov_rcx_rax();
                let elem = if at.is_ptr() { at.base() } else { B::U64 };
                self.load_ptr(1, Ty::B(elem));
            }
            Expr::Bin(op, l, r) => {
                // Constant folding: compute binops on two literals at compile
                // time instead of emitting push/pop + apply_bin at runtime.
                if let (Expr::Lit(a), Expr::Lit(b)) = (l.as_ref(), r.as_ref()) {
                    if let Some(v) = const_val_bin(op.as_str(), *a, *b) {
                        self.movabs(v);
                        return;
                    }
                }
                let lt = self.ety(l);
                let rt = self.ety(r);
                let op = op.clone();
                if lt.is_ptr() && rt.is_ptr() && op == "-" {
                    self.eval(l);
                    self.push_rax();
                    self.eval(r);
                    self.pop_rcx();
                    self.apply_bin("-", false);
                    let shift = lt.base().size().trailing_zeros() as u8;
                    self.bs(&[0x48, 0xC1, 0xF8, shift]); // sar rax, log2(size)
                } else if lt.is_ptr() && (op == "+" || op == "-") {
                    // ptr +- int
                    self.eval(l);
                    self.push_rax();
                    self.eval(r);
                    self.scale_rax(lt.base().size());
                    self.pop_rcx();
                    if op == "+" {
                        self.bs(&[0x48, 0x01, 0xC8]); // add rax, rcx
                    } else {
                        self.bs(&[0x48, 0xF7, 0xD8]); // neg rax
                        self.bs(&[0x48, 0x01, 0xC8]);
                    }
                } else if rt.is_ptr() && op == "+"
                    && !(self.ety(l).is_ptr())
                {
                    // int + ptr
                    self.eval(l);
                    self.push_rax();
                    self.eval(r);
                    // rax = ptr, rcx = int; scale int (int in rcx)
                    self.pop_rcx();
                    self.bs(&[0x48, 0x91]); // xchg rax, rcx: rax=int, rcx=ptr
                    self.scale_rax(rt.base().size());
                    self.bs(&[0x48, 0x01, 0xC8]); // add rax, rcx (ptr)
                } else {
                    self.eval(l);
                    self.push_rax();
                    self.eval(r);
                    self.pop_rcx();
                    let uns = if op == ">>" {
                        Self::unsigned(lt)
                    } else {
                        Self::unsigned(lt) || Self::unsigned(rt)
                    };
                    self.apply_bin(&op, uns);
                }
            }
            Expr::Log(is_and, l, r) => {
                if let (Expr::Lit(a), Expr::Lit(b)) = (l.as_ref(), r.as_ref()) {
                    let v = if *is_and { (*a != 0 && *b != 0) as u64 } else { (*a != 0 || *b != 0) as u64 };
                    self.movabs(v);
                    return;
                }
                let is_and = *is_and;
                let lfalse = self.lab();
                let lend = self.lab();
                self.eval(l);
                self.test_rax();
                if is_and {
                    self.jcc32(0x4, lfalse); // je
                    self.eval(r);
                    self.test_rax();
                    self.jcc32(0x4, lfalse);
                    self.movabs(1);
                    self.jmp32(lend);
                    self.le(lfalse);
                    self.movabs(0);
                    self.le(lend);
                } else {
                    self.jcc32(0x5, lfalse); // jne → true
                    self.eval(r);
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
                self.assign(opv, l, r);
            }
            Expr::Inc(x, d) => self.incr(x, *d),
        }
    }

    fn scale_rax(&mut self, sz: u64) {
        match sz {
            1 => {}
            2 => self.shl_rax(1),
            4 => self.shl_rax(2),
            _ => self.shl_rax(3),
        }
    }

    fn assign(&mut self, op: Option<String>, l: &Expr, r: &Expr) {
        match l {
            Expr::Id(name) => {
                if let Some(slot) = self.lmap.get(name) {
                    let (ty, elems, off) = (slot.ty, slot.elems, slot.off);
                    if elems > 0 {
                        fail("array assignment not supported", self.line);
                    }
                    match op {
                        None => {
                            self.eval(r);
                            self.store_local(off, ty);
                        }
                        Some(o) if o == "=" => {
                            self.eval(r);
                            self.store_local(off, ty);
                        }
                        Some(o) => {
                            self.load_local(off, ty);
                            self.push_rax();
                            self.eval(r);
                            let comp = &o[..o.len() - 1];
                            if ty.is_ptr() && (comp == "+" || comp == "-") {
                                self.scale_rax(ty.base().size());
                            }
                            self.pop_rcx();
                            self.apply_bin(comp, Self::unsigned(ty));
                            self.store_local(off, ty);
                        }
                    }
                } else if let Some(&g) = self.gmap.get(name) {
                    if self.globals[g].elems > 0 {
                        fail("array assignment not supported", self.line);
                    }
                    let ty = self.globals[g].ty;
                    self.movabs_g(g); // rax = address
                    // Address-holding protocol: the address lives on the
                    // stack across the RHS eval (which needs rcx as its own
                    // scratch and may call), then pops back into rcx.
                    self.push_rax(); // addr
                    match op.as_deref() {
                        None | Some("=") => {
                            self.eval(r);
                            self.pop_rcx(); // addr
                            self.store_ptr(1, ty);
                        }
                        Some(comp_op) => {
                            self.mov_rcx_rax();
                            self.load_ptr(1, ty); // old value → rax
                            self.push_rax(); // old
                            self.eval(r);
                            if ty.is_ptr() && (comp_op == "+=" || comp_op == "-=") {
                                self.scale_rax(ty.base().size());
                            }
                            self.pop_rcx(); // old (lhs)
                            self.apply_bin(&comp_op[..comp_op.len() - 1], Self::unsigned(ty));
                            self.pop_rcx(); // addr
                            self.store_ptr(1, ty);
                        }
                    }
                } else {
                    let ln = self.line;
                    fail(&format!("unknown variable `{name}`"), ln);
                }
            }
            Expr::Deref(p) => {
                let pt = self.ety(p);
                let elem = if pt.is_ptr() { pt.base() } else { B::U64 };
                self.eval(p); // rax = address
                self.push_rax(); // addr
                match op.as_deref() {
                    None | Some("=") => {
                        self.eval(r);
                        self.pop_rcx(); // addr
                        self.store_ptr(1, Ty::B(elem));
                    }
                    Some(comp_op) => {
                        self.mov_rcx_rax();
                        self.load_ptr(1, Ty::B(elem)); // old value → rax
                        self.push_rax(); // old
                        self.eval(r);
                        self.pop_rcx(); // old (lhs)
                        self.apply_bin(&comp_op[..comp_op.len() - 1], elem == B::U64);
                        self.pop_rcx(); // addr
                        self.store_ptr(1, Ty::B(elem));
                    }
                }
            }
            Expr::Index(base, ix) => {
                let bt = self.ety(base);
                let elem = if bt.is_ptr() { bt.base() } else { B::U64 };
                self.eval(base);
                self.push_rax();
                self.eval(ix);
                self.scale_rax(elem.size());
                self.pop_rcx();
                self.bs(&[0x48, 0x01, 0xC8]); // add rax, rcx → address
                self.push_rax(); // addr
                match op.as_deref() {
                    None | Some("=") => {
                        self.eval(r);
                        self.pop_rcx(); // addr
                        self.store_ptr(1, Ty::B(elem));
                    }
                    Some(comp_op) => {
                        self.mov_rcx_rax();
                        self.load_ptr(1, Ty::B(elem)); // old value → rax
                        self.push_rax(); // old
                        self.eval(r);
                        self.pop_rcx(); // old (lhs)
                        self.apply_bin(&comp_op[..comp_op.len() - 1], elem == B::U64);
                        self.pop_rcx(); // addr
                        self.store_ptr(1, Ty::B(elem));
                    }
                }
            }
            other => {
                let ln = self.line;
                fail(&format!("invalid assignment target: {other:?}"), ln);
            }
        }
    }

    fn incr(&mut self, x: &Expr, d: i64) {
        match x {
            Expr::Id(name) => {
                if let Some(slot) = self.lmap.get(name) {
                    let (ty, elems, off) = (slot.ty, slot.elems, slot.off);
                    if elems > 0 {
                        fail("++/-- not supported on arrays", self.line);
                    }
                    let step = (if ty.is_ptr() { ty.base().size() } else { 1 }) as i64 * d;
                    self.load_local(off, ty);
                    self.push_rax();
                    self.add_rax_imm(step);
                    self.store_local(off, ty);
                    self.pop_rax();
                } else if let Some(&g) = self.gmap.get(name) {
                    if self.globals[g].elems > 0 {
                        fail("++/-- not supported on arrays", self.line);
                    }
                    let ty = self.globals[g].ty;
                    let step = (if ty.is_ptr() { ty.base().size() } else { 1 }) as i64 * d;
                    self.movabs_g(g);
                    self.mov_rcx_rax();
                    self.mov_rdx_rcx();
                    self.load_ptr(2, ty);
                    self.push_rax();
                    self.add_rax_imm(step);
                    self.store_ptr(2, ty);
                    self.pop_rax();
                } else {
                    let ln = self.line;
                    fail(&format!("++/-- on unknown `{name}`"), ln);
                }
            }
            Expr::Deref(p) => {
                let pt = self.ety(p);
                let elem = if pt.is_ptr() { pt.base() } else { B::U64 };
                let step = elem.size() as i64 * d;
                self.eval(p);
                self.mov_rcx_rax();
                self.mov_rdx_rcx();
                self.load_ptr(2, Ty::B(elem));
                self.push_rax();
                self.add_rax_imm(step);
                self.store_ptr(2, Ty::B(elem));
                self.pop_rax();
            }
            Expr::Index(base, ix) => {
                let bt = self.ety(base);
                let elem = if bt.is_ptr() { bt.base() } else { B::U64 };
                let step = elem.size() as i64 * d;
                self.eval(base);
                self.push_rax();
                self.eval(ix);
                self.scale_rax(elem.size());
                self.pop_rcx();
                self.bs(&[0x48, 0x01, 0xC8]);
                self.mov_rcx_rax();
                self.mov_rdx_rcx();
                self.load_ptr(2, Ty::B(elem));
                self.push_rax();
                self.add_rax_imm(step);
                self.store_ptr(2, Ty::B(elem));
                self.pop_rax();
            }
            other => {
                let ln = self.line;
                fail(&format!("++/-- not supported on {other:?}"), ln);
            }
        }
    }
}

enum Res {
    Fn(usize),
    Api(u64),
}

/// (REX byte, reg field bits) for a SysV integer arg register.
fn arg_reg(k: usize) -> (u8, u8) {
    match k {
        // rdi/rsi/rdx/rcx need no extension: REX = W only (0x48). A 0x49 here
        // would set REX.B and reinterpret rbp as r13 / rsp as r12!
        0 => (0x48, 7), // rdi
        1 => (0x48, 6), // rsi
        2 => (0x48, 2), // rdx
        3 => (0x48, 1), // rcx
        4 => (0x4C, 0), // r8: REX.W|R (reg field extended)
        _ => (0x4C, 1), // r9: REX.W|R
    }
}

// ================================================================ finalize ==

struct Final<'g> {
    code_len: u64,
    goff: Vec<u64>,
    soff: Vec<u64>,
    globals: &'g [Global],
}

fn finalize(mut cg: Cg) -> Vec<u8> {
    let code_len = cg.code.len() as u64;

    // --- assemble data section --
    let mut data: Vec<u8> = Vec::new();
    let mut goff = Vec::new();
    for g in &cg.globals {
        while data.len() % 8 != 0 {
            data.push(0);
        }
        goff.push(data.len() as u64);
        let size = if g.elems > 0 { g.elems * g.ty.bytes() } else { g.ty.bytes() };
        data.extend(core::iter::repeat_n(0u8, size as usize));
    }
    let mut soff = vec![0u64; cg.strings.len()];
    for (i, s) in cg.strings.iter().enumerate() {
        soff[i] = data.len() as u64;
        data.extend_from_slice(s);
    }

    let fin = Final { code_len, goff, soff, globals: &cg.globals };

    // --- bake global initializers ---
    for (gi, g) in cg.globals.iter().enumerate() {
        if let Some(init) = &g.init {
            let start = fin.goff[gi] as usize;
            let v = match init {
                Expr::Neg(inner) => const_val(inner).map(|x| (x as i64).wrapping_neg() as u64),
                Expr::Cast(_, inner) => const_val(inner),
                other => const_val(other),
            };
            match (init, v) {
                (Expr::Str(sid), _) => {
                    let a = LOAD_BASE + HDR_LEN + fin.code_len + fin.soff[*sid as usize];
                    data[start..start + 8].copy_from_slice(&a.to_le_bytes());
                }
                (_, Some(v)) => {
                    let bs: Vec<u8> = match fin.globals[gi].ty.bytes() {
                        1 => vec![v as u8],
                        2 => (v as u16).to_le_bytes().to_vec(),
                        4 => (v as u32).to_le_bytes().to_vec(),
                        _ => v.to_le_bytes().to_vec(),
                    };
                    data[start..start + bs.len()].copy_from_slice(&bs);
                }
                _ => {
                    fail("global initializers must be constant or a string literal", g.line);
                }
            }
        }
    }

    let data_off = HDR_LEN + code_len;

    // --- patch fixes ---
    for fix in cg.fixes.drain(..) {
        match fix {
            Fix::Label { at, end, lbl } => {
                let Some(target) = cg.labels.get(&lbl) else {
                    panic!("hcc: internal: label {lbl} never placed");
                };
                let rel = *target as i64 - (end as i64);
                cg.code[at as usize..at as usize + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }
            Fix::CallFn { at, end, idx } => {
                // Both ends live inside the code section: target IP =
                // LOAD_BASE + HDR_LEN + foff[idx], source IP = LOAD_BASE +
                // HDR_LEN + end. HDR_LEN cancels — adding it here would call
                // 16 bytes past every internal function.
                let rel = cg.foff[idx] as i64 - end as i64;
                cg.code[at as usize..at as usize + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }
            Fix::Abs { at, addr } => {
                let a = match addr {
                    Abs::Str(s) => LOAD_BASE + HDR_LEN + fin.code_len + fin.soff[s as usize],
                    Abs::Glob(g) => LOAD_BASE + HDR_LEN + fin.code_len + fin.goff[g],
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

    let mut blob: Vec<u8> = Vec::with_capacity((HDR_LEN + code_len + data.len() as u64) as usize);
    blob.extend_from_slice(&HDR_MAGIC.to_le_bytes());
    blob.extend_from_slice(&(entry_off as u32).to_le_bytes());
    blob.extend_from_slice(&((HDR_LEN + code_len + data.len() as u64) as u32).to_le_bytes());
    blob.extend_from_slice(&(data_off as u32).to_le_bytes());
    blob.extend_from_slice(&cg.code);
    blob.extend_from_slice(&data);
    blob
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
        Expr::Bin(op, a, b) => {
            let (x, y) = (const_val(a)? as i64, const_val(b)? as i64);
            (match op.as_str() {
                "+" => x.wrapping_add(y),
                "-" => x.wrapping_sub(y),
                "*" => x.wrapping_mul(y),
                "/" => {
                    if y == 0 {
                        0
                    } else {
                        x / y
                    }
                }
                "%" => {
                    if y == 0 {
                        0
                    } else {
                        x % y
                    }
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
            }) as u64
        }
        Expr::Log(is_and, a, b) => {
            let (x, y) = (const_val(a)?, const_val(b)?);
            (if *is_and { x != 0 && y != 0 } else { x != 0 || y != 0 }) as u64
        }
        _ => return None,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: hcc <in.HC> <out.bin> [--api <kernel_api.nm>]");
        std::process::exit(1);
    }
    let src = fs::read(&args[1]).unwrap_or_else(|e| {
        eprintln!("hcc: reading {}: {e}", args[1]);
        exit(1);
    });
    let mut api = HashMap::new();
    if let Some(pos) = args.iter().position(|a| a == "--api") {
        let path = args.get(pos + 1).unwrap_or_else(|| {
            eprintln!("hcc: --api needs a file argument");
            exit(1);
        });
        let nm = fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("hcc: reading {}: {e}", path);
            exit(1);
        });
        for line in nm.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() == 2 && f[0].starts_with("HC_") {
                if let Ok(a) = u64::from_str_radix(f[1].trim_start_matches("0x"), 16) {
                    api.insert(f[0].to_string(), a);
                }
            }
        }
    }
    let (globals, fns, strings) = lexparse::parse(&src, &args[1]);
    let mut cg = Cg::new(fns, globals, strings, api);
    for fi in 0..cg.fns.len() {
        cg.emit_fn(fi);
    }
    let blob = finalize(cg);
    fs::write(&args[2], &blob).unwrap_or_else(|e| {
        eprintln!("hcc: writing {}: {e}", args[2]);
        exit(1);
    });
}
