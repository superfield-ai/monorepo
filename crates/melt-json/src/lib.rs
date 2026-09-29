//! Strict JSON (RFC 8259) parser and serializer. Standard library only.
//!
//! Strictness is the point. Melt reads JSON from clients, workers, and probes, so the parser
//! refuses anything ambiguous: duplicate object keys, lone surrogates, control characters in strings,
//! leading zeros, trailing commas, trailing data, and nesting past a depth limit.
//! Objects are `BTreeMap`s, so output is canonical (sorted keys), which suits hashing and signing.

use std::collections::BTreeMap;
use std::fmt;

pub const DEFAULT_MAX_DEPTH: usize = 128;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// Byte offset into the input where parsing stopped.
    pub offset: usize,
    pub message: &'static str,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "json error at byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for Error {}

pub fn parse(input: &str) -> Result<Value, Error> {
    parse_with_depth(input, DEFAULT_MAX_DEPTH)
}

pub fn parse_with_depth(input: &str, max_depth: usize) -> Result<Value, Error> {
    let mut p = Parser {
        s: input.as_bytes(),
        pos: 0,
        max_depth,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.pos != p.s.len() {
        return Err(p.err("trailing data after value"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    max_depth: usize,
}

impl Parser<'_> {
    fn err(&self, message: &'static str) -> Error {
        Error {
            offset: self.pos,
            message,
        }
    }

    fn ws(&mut self) {
        while matches!(self.s.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn eat(&mut self, lit: &[u8], message: &'static str) -> Result<(), Error> {
        if self.s[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(self.err(message))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, Error> {
        if depth > self.max_depth {
            return Err(self.err("nesting too deep"));
        }
        match self.peek() {
            None => Err(self.err("unexpected end of input")),
            Some(b'n') => self.eat(b"null", "invalid literal").map(|()| Value::Null),
            Some(b't') => self
                .eat(b"true", "invalid literal")
                .map(|()| Value::Bool(true)),
            Some(b'f') => self
                .eat(b"false", "invalid literal")
                .map(|()| Value::Bool(false)),
            Some(b'"') => self.string().map(Value::String),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.err("unexpected character")),
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, Error> {
        self.pos += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.ws();
            items.push(self.value(depth + 1)?);
            self.ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, Error> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected string key"));
            }
            let key_at = self.pos;
            let key = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':'"));
            }
            self.pos += 1;
            self.ws();
            let v = self.value(depth + 1)?;
            if map.insert(key, v).is_some() {
                return Err(Error {
                    offset: key_at,
                    message: "duplicate object key",
                });
            }
            self.ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, Error> {
        let digits = self
            .s
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| self.err("short \\u escape"))?;
        let mut v = 0u32;
        for &d in digits {
            let n = match d {
                b'0'..=b'9' => d - b'0',
                b'a'..=b'f' => d - b'a' + 10,
                b'A'..=b'F' => d - b'A' + 10,
                _ => return Err(self.err("bad hex digit in \\u escape")),
            };
            v = v * 16 + u32::from(n);
        }
        self.pos += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, Error> {
        self.pos += 1; // opening quote
        let mut out = String::new();
        loop {
            let start = self.pos;
            // Copy a run of plain bytes. The input is &str, so runs of non-special bytes are valid UTF-8.
            while let Some(&b) = self.s.get(self.pos) {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            out.push_str(
                std::str::from_utf8(&self.s[start..self.pos])
                    .map_err(|_| self.err("invalid utf-8"))?,
            );
            match self.peek() {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if !self.s[self.pos..].starts_with(b"\\u") {
                                    return Err(self.err("lone high surrogate"));
                                }
                                self.pos += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(
                                        self.err("high surrogate not followed by low surrogate")
                                    );
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&hi) {
                                return Err(self.err("lone low surrogate"));
                            } else {
                                hi
                            };
                            out.push(
                                char::from_u32(cp).ok_or_else(|| self.err("invalid code point"))?,
                            );
                        }
                        _ => return Err(self.err("invalid escape")),
                    }
                }
                Some(_) => return Err(self.err("control character in string")),
            }
        }
    }

    fn number(&mut self) -> Result<Value, Error> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("leading zero"));
                }
            }
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.err("digit expected")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("digit expected after '.'"));
            }
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("digit expected in exponent"));
            }
            self.digits();
        }
        let text =
            std::str::from_utf8(&self.s[start..self.pos]).map_err(|_| self.err("invalid utf-8"))?;
        if !is_float {
            if let Ok(i) = text.parse::<i64>() {
                return Ok(Value::Int(i));
            }
        }
        match text.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Value::Float(f)),
            _ => Err(self.err("number out of range")),
        }
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
    }
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(m) => m.get(key),
            _ => None,
        }
    }

    pub fn index(&self, i: usize) -> Option<&Value> {
        match self {
            Value::Array(a) => a.get(i),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 => {
                Some(*f as i64)
            }
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Value {
    /// Compact, canonical output. Returns an error for NaN or infinity, which JSON cannot carry.
    pub fn to_json(&self) -> Result<String, NonFinite> {
        let mut out = String::new();
        self.write(&mut out)?;
        Ok(out)
    }

    fn write(&self, out: &mut String) -> Result<(), NonFinite> {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Int(i) => out.push_str(&i.to_string()),
            Value::Float(f) => {
                if !f.is_finite() {
                    return Err(NonFinite);
                }
                let s = f.to_string();
                out.push_str(&s);
                // Keep floats floats: `1` would re-parse as an integer.
                if !s.contains(['.', 'e', 'E']) {
                    out.push_str(".0");
                }
            }
            Value::String(s) => write_string(out, s),
            Value::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out)?;
                }
                out.push(']');
            }
            Value::Object(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(out, k);
                    out.push(':');
                    v.write(out)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct NonFinite;

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Value {
        parse(s).unwrap_or_else(|e| panic!("{s:?}: {e}"))
    }

    fn bad(s: &str) -> Error {
        parse(s).expect_err(s)
    }

    #[test]
    fn accepts_the_basics() {
        assert_eq!(ok("null"), Value::Null);
        assert_eq!(ok(" true "), Value::Bool(true));
        assert_eq!(ok("-0"), Value::Int(0));
        assert_eq!(ok("12"), Value::Int(12));
        assert_eq!(ok("1.5e2"), Value::Float(150.0));
        assert_eq!(ok("\"a\\nb\""), Value::String("a\nb".into()));
        assert_eq!(
            ok("[1, [2], {}]").index(1).unwrap().index(0),
            Some(&Value::Int(2))
        );
        assert_eq!(
            ok("{\"a\": {\"b\": 3}}").get("a").unwrap().get("b"),
            Some(&Value::Int(3))
        );
    }

    #[test]
    fn rejects_malformed_input() {
        for s in [
            "",
            "nul",
            "tru",
            "01",
            "-",
            "1.",
            ".5",
            "1e",
            "1e+",
            "+1",
            "[1,]",
            "[1 2]",
            "{\"a\":1,}",
            "{a:1}",
            "{\"a\" 1}",
            "\"abc",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\ud800\"",
            "\"\\udc00\"",
            "\"\\ud800\\u0041\"",
            "[",
            "{",
            "1 2",
            "[] x",
            "\u{feff}1",
            "'a'",
            "NaN",
            "Infinity",
            "-Infinity",
            "0x10",
        ] {
            assert!(parse(s).is_err(), "must reject {s:?}");
        }
        assert!(parse("\"a\u{1}b\"").is_err(), "raw control character");
        assert!(parse("\"a\nb\"").is_err(), "raw newline");
    }

    #[test]
    fn duplicate_keys_are_refused() {
        let e = bad("{\"a\":1,\"a\":2}");
        assert_eq!(e.message, "duplicate object key");
    }

    #[test]
    fn depth_is_limited() {
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        assert_eq!(bad(&deep).message, "nesting too deep");
        assert!(parse_with_depth(&format!("{}1{}", "[".repeat(10), "]".repeat(10)), 10).is_ok());
        assert!(parse_with_depth(&format!("{}1{}", "[".repeat(11), "]".repeat(11)), 10).is_err());
    }

    #[test]
    fn unicode_escapes_and_pairs() {
        assert_eq!(ok("\"\\u00e9\"").as_str(), Some("é"));
        assert_eq!(ok("\"\\ud83d\\ude00\"").as_str(), Some("😀"));
        assert_eq!(ok("\"héllo ✓ 😀\"").as_str(), Some("héllo ✓ 😀"));
    }

    #[test]
    fn integers_overflow_to_float() {
        assert_eq!(ok("9223372036854775807"), Value::Int(i64::MAX));
        assert_eq!(
            ok("9223372036854775808"),
            Value::Float(9_223_372_036_854_775_808.0)
        );
        assert!(parse("1e999").is_err(), "out of range");
    }

    #[test]
    fn output_is_canonical_and_round_trips() {
        let v = ok("{\"b\":[1,2.5,\"x\\u0001\"],\"a\":null,\"c\":1.0}");
        let text = v.to_json().unwrap();
        assert_eq!(text, "{\"a\":null,\"b\":[1,2.5,\"x\\u0001\"],\"c\":1.0}");
        assert_eq!(ok(&text), v);
    }

    #[test]
    fn non_finite_cannot_be_written() {
        assert_eq!(Value::Float(f64::NAN).to_json(), Err(NonFinite));
        assert_eq!(
            Value::Array(vec![Value::Float(f64::INFINITY)]).to_json(),
            Err(NonFinite)
        );
    }

    #[test]
    fn error_offsets_point_at_the_problem() {
        assert_eq!(bad("[1, x]").offset, 4);
        assert_eq!(bad("{\"a\":1,\"a\":2}").offset, 7);
    }

    #[test]
    fn accessors() {
        let v = ok("{\"n\":3.0,\"s\":\"x\",\"b\":true,\"a\":[1]}");
        assert_eq!(v.get("n").unwrap().as_i64(), Some(3));
        assert_eq!(v.get("s").unwrap().as_str(), Some("x"));
        assert_eq!(v.get("b").unwrap().as_bool(), Some(true));
        assert_eq!(v.get("a").unwrap().as_array().map(<[Value]>::len), Some(1));
        assert!(v.get("missing").is_none());
        assert!(v.as_object().is_some());
    }

    #[test]
    fn every_string_survives_a_round_trip() {
        let mut s = String::new();
        for cp in (0u32..0x3000).chain(0x1F600..0x1F610) {
            if let Some(c) = char::from_u32(cp) {
                s.push(c);
            }
        }
        let v = Value::String(s);
        assert_eq!(ok(&v.to_json().unwrap()), v);
    }

    #[test]
    fn mutated_input_never_panics() {
        let seed = "{\"a\":[1,-2.5e3,\"x\\u00e9\\ud83d\\ude00\",true,null,{\"b\":{}}],\"c\":\"d\"}";
        let bytes = seed.as_bytes();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let mut m = bytes.to_vec();
            for _ in 0..(1 + next() % 4) {
                let i = (next() as usize) % m.len();
                match next() % 3 {
                    0 => m[i] = (next() % 128) as u8,
                    1 => {
                        m.remove(i);
                        if m.is_empty() {
                            m.push(b'0');
                        }
                    }
                    _ => m.insert(i, b"{}[]\",:\\\"0e-."[(next() % 12) as usize]),
                }
            }
            if let Ok(text) = String::from_utf8(m) {
                if let Ok(v) = parse(&text) {
                    // Anything accepted must serialize and parse back to the same value.
                    if let Ok(out) = v.to_json() {
                        assert_eq!(parse(&out).unwrap(), v, "{text:?}");
                    }
                }
            }
        }
    }
}
