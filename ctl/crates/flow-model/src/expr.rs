//! The typed `${{ }}` expression grammar: one AST, one evaluator.
//!
//! This sits beside the legacy `if:` conditions in `conditions.rs` and the
//! matrix substitution in `parse.rs`, and changes neither. Nothing calls it
//! unless a caller opts in, which is what the versioned workflow envelope is
//! for.
//!
//! Grammar (lowest to highest precedence):
//! `||`, `&&`, `==` `!=`, `<` `<=` `>` `>=`, unary `!`, then postfix access
//! (`a.b`, `a['b']`, `a[0]`) over literals, calls and parentheses.
//! Literals are `'text'` (a doubled `''` is a quote), numbers, `true`,
//! `false` and `null`. Functions: `contains`, `startsWith`, `endsWith`,
//! `format`.
//!
//! Types are strict: `!`, `&&` and `||` take booleans, ordering takes
//! numbers. Context lookups have the type `Any` until the value is read, so
//! those operands are checked at evaluation time. Every error carries the byte
//! offset, line and column of the offending operand.
//!
//! Evaluation is a pure walk over the AST. It never starts a process. Values
//! reach a shell step only through [`bind_for_shell`], which leaves the
//! command text free of every value and returns them as environment
//! variables.

use serde_json::Value;
use std::fmt;

/// A type error or syntax error, with a real position into the source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExprError {
    pub message: String,
    /// Byte offset into the source.
    pub offset: usize,
    /// 1-based line.
    pub line: usize,
    /// 1-based column, counted in characters.
    pub column: usize,
}

impl ExprError {
    pub(crate) fn at(src: &str, offset: usize, message: impl Into<String>) -> Self {
        let offset = offset.min(src.len());
        let before = &src[..offset];
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        ExprError {
            message: message.into(),
            offset,
            line,
            column,
        }
    }
}

impl fmt::Display for ExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (line {}, column {}, offset {})",
            self.message, self.line, self.column, self.offset
        )
    }
}

impl std::error::Error for ExprError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Null,
    Bool,
    Number,
    String,
    /// Known only once a context value is read.
    Any,
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Ty::Null => "null",
            Ty::Bool => "boolean",
            Ty::Number => "number",
            Ty::String => "string",
            Ty::Any => "any",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    /// Byte offset of the first character of this node.
    pub start: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    /// A root context name such as `matrix`.
    Ident(String),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
}

// ---------------------------------------------------------------- lexer

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(f64),
    Op(&'static str),
    End,
}

fn lex(src: &str) -> Result<Vec<(Tok, usize)>, ExprError> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' {
            let start = i;
            i += 1;
            let mut s = String::new();
            loop {
                match src[i..].chars().next() {
                    None => return Err(ExprError::at(src, start, "unterminated string")),
                    Some('\'') if src[i + 1..].starts_with('\'') => {
                        s.push('\'');
                        i += 2;
                    }
                    Some('\'') => {
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            out.push((Tok::Str(s), start));
        } else if c.is_ascii_digit()
            || (c == '-' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            let n = src[start..i]
                .parse::<f64>()
                .map_err(|_| ExprError::at(src, start, "invalid number"))?;
            out.push((Tok::Num(n), start));
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-') {
                i += 1;
            }
            out.push((Tok::Ident(src[start..i].to_string()), start));
        } else {
            let two = src.get(i..i + 2).unwrap_or("");
            let op = match two {
                "&&" => Some("&&"),
                "||" => Some("||"),
                "==" => Some("=="),
                "!=" => Some("!="),
                "<=" => Some("<="),
                ">=" => Some(">="),
                _ => None,
            };
            if let Some(op) = op {
                out.push((Tok::Op(op), i));
                i += 2;
                continue;
            }
            let op = match c {
                '<' => "<",
                '>' => ">",
                '!' => "!",
                '(' => "(",
                ')' => ")",
                '[' => "[",
                ']' => "]",
                '.' => ".",
                ',' => ",",
                _ => return Err(ExprError::at(src, i, format!("unexpected character {c:?}"))),
            };
            out.push((Tok::Op(op), i));
            i += 1;
        }
    }
    out.push((Tok::End, src.len()));
    Ok(out)
}

// --------------------------------------------------------------- parser

struct Parser<'a> {
    src: &'a str,
    toks: Vec<(Tok, usize)>,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].0
    }
    fn here(&self) -> usize {
        self.toks[self.pos].1
    }
    fn bump(&mut self) {
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
    }
    fn eat(&mut self, op: &str) -> bool {
        if matches!(self.peek(), Tok::Op(o) if *o == op) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn err(&self, msg: impl Into<String>) -> ExprError {
        ExprError::at(self.src, self.here(), msg)
    }
    fn expect(&mut self, op: &str) -> Result<(), ExprError> {
        if self.eat(op) {
            Ok(())
        } else {
            Err(self.err(format!("expected `{op}`")))
        }
    }

    fn binary(
        &mut self,
        ops: &[(&str, BinOp)],
        next: fn(&mut Self) -> Result<Expr, ExprError>,
    ) -> Result<Expr, ExprError> {
        let mut left = next(self)?;
        'outer: loop {
            for (text, op) in ops {
                if matches!(self.peek(), Tok::Op(o) if o == text) {
                    self.bump();
                    let right = next(self)?;
                    let start = left.start;
                    left = Expr {
                        kind: ExprKind::Bin(*op, Box::new(left), Box::new(right)),
                        start,
                    };
                    continue 'outer;
                }
            }
            return Ok(left);
        }
    }

    fn or(&mut self) -> Result<Expr, ExprError> {
        self.binary(&[("||", BinOp::Or)], Self::and)
    }
    fn and(&mut self) -> Result<Expr, ExprError> {
        self.binary(&[("&&", BinOp::And)], Self::equality)
    }
    fn equality(&mut self) -> Result<Expr, ExprError> {
        self.binary(&[("==", BinOp::Eq), ("!=", BinOp::Ne)], Self::relational)
    }
    fn relational(&mut self) -> Result<Expr, ExprError> {
        self.binary(
            &[
                ("<=", BinOp::Le),
                (">=", BinOp::Ge),
                ("<", BinOp::Lt),
                (">", BinOp::Gt),
            ],
            Self::unary,
        )
    }
    fn unary(&mut self) -> Result<Expr, ExprError> {
        let start = self.here();
        if self.eat("!") {
            let inner = self.unary()?;
            return Ok(Expr {
                kind: ExprKind::Not(Box::new(inner)),
                start,
            });
        }
        self.postfix()
    }
    fn postfix(&mut self) -> Result<Expr, ExprError> {
        let mut e = self.primary()?;
        loop {
            let start = e.start;
            if self.eat(".") {
                match self.peek().clone() {
                    Tok::Ident(name) => {
                        self.bump();
                        e = Expr {
                            kind: ExprKind::Field(Box::new(e), name),
                            start,
                        };
                    }
                    _ => return Err(self.err("expected a field name after `.`")),
                }
            } else if self.eat("[") {
                let idx = self.or()?;
                self.expect("]")?;
                e = Expr {
                    kind: ExprKind::Index(Box::new(e), Box::new(idx)),
                    start,
                };
            } else {
                return Ok(e);
            }
        }
    }
    fn primary(&mut self) -> Result<Expr, ExprError> {
        let start = self.here();
        let kind = match self.peek().clone() {
            Tok::Str(s) => {
                self.bump();
                ExprKind::Str(s)
            }
            Tok::Num(n) => {
                self.bump();
                ExprKind::Number(n)
            }
            Tok::Ident(name) => {
                self.bump();
                match name.as_str() {
                    "true" => ExprKind::Bool(true),
                    "false" => ExprKind::Bool(false),
                    "null" => ExprKind::Null,
                    _ if self.eat("(") => {
                        let mut args = Vec::new();
                        if !self.eat(")") {
                            loop {
                                args.push(self.or()?);
                                if self.eat(")") {
                                    break;
                                }
                                self.expect(",")?;
                            }
                        }
                        ExprKind::Call(name, args)
                    }
                    _ => ExprKind::Ident(name),
                }
            }
            Tok::Op("(") => {
                self.bump();
                let inner = self.or()?;
                self.expect(")")?;
                return Ok(inner);
            }
            Tok::End => return Err(self.err("unexpected end of expression")),
            _ => return Err(self.err("unexpected token")),
        };
        Ok(Expr { kind, start })
    }
}

/// Parse and statically type-check one expression (the text between
/// `${{` and `}}`).
pub fn parse_expr(src: &str) -> Result<Expr, ExprError> {
    parse_expr_at(src, src, 0)
}

/// `full` is the text positions are reported against and `base` is where
/// `src` begins inside it.
fn parse_expr_at(src: &str, full: &str, base: usize) -> Result<Expr, ExprError> {
    let rebase = |e: ExprError| ExprError::at(full, base + e.offset, e.message);
    let mut toks = lex(src).map_err(rebase)?;
    for t in &mut toks {
        t.1 += base;
    }
    // Token offsets are absolute from here on, so every later error and
    // every node position is already against the full text.
    let mut p = Parser {
        src: full,
        toks,
        pos: 0,
    };
    let e = p.or()?;
    if !matches!(p.peek(), Tok::End) {
        return Err(p.err("unexpected trailing input"));
    }
    infer(&e, full)?;
    Ok(e)
}

// ----------------------------------------------------------- type check

fn ok_ty(have: Ty, want: Ty) -> bool {
    have == Ty::Any || have == want
}

fn infer(e: &Expr, src: &str) -> Result<Ty, ExprError> {
    let need = |sub: &Expr, want: Ty, what: &str| -> Result<(), ExprError> {
        let t = infer(sub, src)?;
        if ok_ty(t, want) {
            Ok(())
        } else {
            Err(ExprError::at(
                src,
                sub.start,
                format!("{what} needs a {want}, found a {t}"),
            ))
        }
    };
    Ok(match &e.kind {
        ExprKind::Null => Ty::Null,
        ExprKind::Bool(_) => Ty::Bool,
        ExprKind::Number(_) => Ty::Number,
        ExprKind::Str(_) => Ty::String,
        ExprKind::Ident(_) => Ty::Any,
        ExprKind::Field(inner, _) => {
            infer(inner, src)?;
            Ty::Any
        }
        ExprKind::Index(inner, idx) => {
            infer(inner, src)?;
            let t = infer(idx, src)?;
            if !(ok_ty(t, Ty::String) || ok_ty(t, Ty::Number)) {
                return Err(ExprError::at(
                    src,
                    idx.start,
                    format!("an index needs a string or number, found a {t}"),
                ));
            }
            Ty::Any
        }
        ExprKind::Not(inner) => {
            need(inner, Ty::Bool, "`!`")?;
            Ty::Bool
        }
        ExprKind::Bin(op, l, r) => match op {
            BinOp::And | BinOp::Or => {
                let what = if *op == BinOp::And { "`&&`" } else { "`||`" };
                need(l, Ty::Bool, what)?;
                need(r, Ty::Bool, what)?;
                Ty::Bool
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                need(l, Ty::Number, "an ordering comparison")?;
                need(r, Ty::Number, "an ordering comparison")?;
                Ty::Bool
            }
            BinOp::Eq | BinOp::Ne => {
                let (a, b) = (infer(l, src)?, infer(r, src)?);
                if a != Ty::Any && b != Ty::Any && a != b && a != Ty::Null && b != Ty::Null {
                    return Err(ExprError::at(
                        src,
                        r.start,
                        format!("cannot compare a {a} with a {b}"),
                    ));
                }
                Ty::Bool
            }
        },
        ExprKind::Call(name, args) => {
            let arity = |n: usize| -> Result<(), ExprError> {
                if args.len() == n {
                    Ok(())
                } else {
                    Err(ExprError::at(
                        src,
                        e.start,
                        format!("{name}() takes {n} arguments, found {}", args.len()),
                    ))
                }
            };
            match name.as_str() {
                "contains" | "startsWith" | "endsWith" => {
                    arity(2)?;
                    for a in args {
                        need(a, Ty::String, &format!("{name}()"))?;
                    }
                    Ty::Bool
                }
                "format" => {
                    if args.is_empty() {
                        return Err(ExprError::at(src, e.start, "format() needs a template"));
                    }
                    need(&args[0], Ty::String, "format()")?;
                    for a in &args[1..] {
                        infer(a, src)?;
                    }
                    Ty::String
                }
                _ => {
                    return Err(ExprError::at(
                        src,
                        e.start,
                        format!("unknown function {name}()"),
                    ))
                }
            }
        }
    })
}

// ------------------------------------------------------------ evaluator

fn ty_of(v: &Value) -> Ty {
    match v {
        Value::Null => Ty::Null,
        Value::Bool(_) => Ty::Bool,
        Value::Number(_) => Ty::Number,
        Value::String(_) => Ty::String,
        _ => Ty::Any,
    }
}

/// A literal number as JSON, whole numbers as integers so `3` equals a
/// context's `3`.
fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// Render a value the way it is spliced into text.
pub fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Evaluate a parsed expression against a JSON context object. `src` is the
/// text the expression was parsed from, used only to report positions.
pub fn eval(e: &Expr, ctx: &Value, src: &str) -> Result<Value, ExprError> {
    let want = |sub: &Expr, ty: Ty, what: &str| -> Result<Value, ExprError> {
        let v = eval(sub, ctx, src)?;
        if ty_of(&v) == ty {
            Ok(v)
        } else {
            Err(ExprError::at(
                src,
                sub.start,
                format!("{what} needs a {ty}, found a {}", ty_of(&v)),
            ))
        }
    };
    Ok(match &e.kind {
        ExprKind::Null => Value::Null,
        ExprKind::Bool(b) => Value::Bool(*b),
        ExprKind::Number(n) => num(*n),
        ExprKind::Str(s) => Value::String(s.clone()),
        ExprKind::Ident(name) => ctx.get(name).cloned().unwrap_or(Value::Null),
        ExprKind::Field(inner, name) => eval(inner, ctx, src)?
            .get(name)
            .cloned()
            .unwrap_or(Value::Null),
        ExprKind::Index(inner, idx) => {
            let base = eval(inner, ctx, src)?;
            match eval(idx, ctx, src)? {
                Value::String(k) => base.get(&k).cloned().unwrap_or(Value::Null),
                Value::Number(n) => n
                    .as_f64()
                    .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                    .and_then(|f| base.get(f as usize))
                    .cloned()
                    .unwrap_or(Value::Null),
                other => {
                    return Err(ExprError::at(
                        src,
                        idx.start,
                        format!(
                            "an index needs a string or number, found a {}",
                            ty_of(&other)
                        ),
                    ))
                }
            }
        }
        ExprKind::Not(inner) => Value::Bool(!want(inner, Ty::Bool, "`!`")?.as_bool().unwrap()),
        ExprKind::Bin(op, l, r) => match op {
            BinOp::And | BinOp::Or => {
                let what = if *op == BinOp::And { "`&&`" } else { "`||`" };
                let a = want(l, Ty::Bool, what)?.as_bool().unwrap();
                // Short-circuit, but still type-check the right side so a
                // wrong-typed operand is not hidden by the left value.
                let b = want(r, Ty::Bool, what)?.as_bool().unwrap();
                Value::Bool(if *op == BinOp::And { a && b } else { a || b })
            }
            BinOp::Eq | BinOp::Ne => {
                let (a, b) = (eval(l, ctx, src)?, eval(r, ctx, src)?);
                let (ta, tb) = (ty_of(&a), ty_of(&b));
                if ta != tb && ta != Ty::Null && tb != Ty::Null {
                    return Err(ExprError::at(
                        src,
                        r.start,
                        format!("cannot compare a {ta} with a {tb}"),
                    ));
                }
                Value::Bool((a == b) == (*op == BinOp::Eq))
            }
            _ => {
                let a = want(l, Ty::Number, "an ordering comparison")?
                    .as_f64()
                    .unwrap();
                let b = want(r, Ty::Number, "an ordering comparison")?
                    .as_f64()
                    .unwrap();
                Value::Bool(match op {
                    BinOp::Lt => a < b,
                    BinOp::Le => a <= b,
                    BinOp::Gt => a > b,
                    _ => a >= b,
                })
            }
        },
        ExprKind::Call(name, args) => {
            let s = |i: usize| -> Result<String, ExprError> {
                Ok(want(&args[i], Ty::String, &format!("{name}()"))?
                    .as_str()
                    .unwrap()
                    .to_string())
            };
            match name.as_str() {
                "contains" => Value::Bool(s(0)?.contains(&s(1)?)),
                "startsWith" => Value::Bool(s(0)?.starts_with(&s(1)?)),
                "endsWith" => Value::Bool(s(0)?.ends_with(&s(1)?)),
                "format" => {
                    let tpl = s(0)?;
                    let vals: Vec<String> = args[1..]
                        .iter()
                        .map(|a| eval(a, ctx, src).map(|v| render(&v)))
                        .collect::<Result<_, _>>()?;
                    let mut out = String::new();
                    let mut rest = tpl.as_str();
                    while let Some(c) = rest.chars().next() {
                        if let Some(r) = rest.strip_prefix("{{") {
                            out.push('{');
                            rest = r;
                        } else if let Some(r) = rest.strip_prefix("}}") {
                            out.push('}');
                            rest = r;
                        } else if let Some(r) = rest.strip_prefix('{') {
                            let end = r.find('}').ok_or_else(|| {
                                ExprError::at(src, args[0].start, "unclosed `{` in format()")
                            })?;
                            let n: usize = r[..end].parse().map_err(|_| {
                                ExprError::at(
                                    src,
                                    args[0].start,
                                    "format() placeholder is not an index",
                                )
                            })?;
                            out.push_str(vals.get(n).ok_or_else(|| {
                                ExprError::at(
                                    src,
                                    args[0].start,
                                    "format() placeholder out of range",
                                )
                            })?);
                            rest = &r[end + 1..];
                        } else {
                            out.push(c);
                            rest = &rest[c.len_utf8()..];
                        }
                    }
                    Value::String(out)
                }
                _ => unreachable!("rejected by the type check"),
            }
        }
    })
}

/// Parse and evaluate one expression.
pub fn evaluate(src: &str, ctx: &Value) -> Result<Value, ExprError> {
    eval(&parse_expr(src)?, ctx, src)
}

// ------------------------------------------------------------- template

/// A string holding zero or more `${{ expr }}` spans.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub source: String,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    Expr(Expr),
}

pub fn parse_template(source: &str) -> Result<Template, ExprError> {
    let mut parts = Vec::new();
    let mut rest = 0;
    while let Some(rel) = source[rest..].find("${{") {
        let open = rest + rel;
        if open > rest {
            parts.push(Part::Text(source[rest..open].to_string()));
        }
        let body = open + 3;
        let close = source[body..]
            .find("}}")
            .ok_or_else(|| ExprError::at(source, open, "`${{` is never closed"))?
            + body;
        parts.push(Part::Expr(parse_expr_at(
            &source[body..close],
            source,
            body,
        )?));
        rest = close + 2;
    }
    if rest < source.len() {
        parts.push(Part::Text(source[rest..].to_string()));
    }
    Ok(Template {
        source: source.to_string(),
        parts,
    })
}

impl Template {
    /// Splice the evaluated values into plain text. For prompts and
    /// labels only. A shell command must use [`bind_for_shell`].
    pub fn render(&self, ctx: &Value) -> Result<String, ExprError> {
        let mut out = String::new();
        for p in &self.parts {
            match p {
                Part::Text(t) => out.push_str(t),
                Part::Expr(e) => out.push_str(&render(&eval_part(e, ctx, &self.source)?)),
            }
        }
        Ok(out)
    }
}

fn eval_part(e: &Expr, ctx: &Value, source: &str) -> Result<Value, ExprError> {
    // Positions inside a template are reported against the whole template
    // text, so the evaluator is run on the template source with the node
    // offsets that parse_expr_at already rebased.
    eval(e, ctx, source)
}

/// A shell command with no value in it, plus the variables that carry them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellBinding {
    pub command: String,
    pub env: Vec<(String, String)>,
}

/// Turn a `run:` template into a command and an environment. Each `${{ }}`
/// becomes a quoted reference to a variable (`"${FORGE_EXPR_0}"`). The value
/// is never part of the command string, so the shell reads it as data.
pub fn bind_for_shell(template: &Template, ctx: &Value) -> Result<ShellBinding, ExprError> {
    bind_for_shell_from(template, ctx, 0)
}

/// [`bind_for_shell`] with the variable numbering starting at `first`, so the
/// commands of one `run:` list can share one environment without two of them
/// naming the same variable.
pub fn bind_for_shell_from(
    template: &Template,
    ctx: &Value,
    first: usize,
) -> Result<ShellBinding, ExprError> {
    let mut command = String::new();
    let mut env = Vec::new();
    for p in &template.parts {
        match p {
            Part::Text(t) => command.push_str(t),
            Part::Expr(e) => {
                let name = format!("FORGE_EXPR_{}", first + env.len());
                let v = render(&eval_part(e, ctx, &template.source)?);
                command.push_str(&format!("\"${{{name}}}\""));
                env.push((name, v));
            }
        }
    }
    Ok(ShellBinding { command, env })
}

#[cfg(test)]
mod tests;
