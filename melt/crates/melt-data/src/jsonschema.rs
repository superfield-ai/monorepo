//! A JSON Schema validator for the subset melt uses. Fails closed.
//!
//! A schema that uses a keyword this validator does not implement is refused at compile time,
//! never silently ignored, because an ignored constraint is a validation hole (blueprint DATA-D-003).
//! Annotation keywords (`title`, `description`, `$schema`, `default`, `examples`, `format`) are accepted and unused.
//!
//! Duplicate object keys in a schema or instance follow `serde_json`: the last one wins.
//!
//! Supported: `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `items`,
//! `minItems`, `maxItems`, `uniqueItems`, `minLength`, `maxLength`, `minimum`, `maximum`,
//! `exclusiveMinimum`, `exclusiveMaximum`, `allOf`, `anyOf`, `oneOf`, `not`.
//! Not supported, so refused: `$ref`, `pattern`, `patternProperties`, `if/then/else`, `dependencies`, and the rest.

use serde_json::Value;
use std::collections::BTreeMap;

const ANNOTATIONS: &[&str] = &[
    "title",
    "description",
    "$schema",
    "$id",
    "default",
    "examples",
    "format",
    "$comment",
];
const MAX_SCHEMA_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// JSON Pointer to the offending value. Empty string is the document root.
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Null,
    Bool,
    Integer,
    Number,
    String,
    Array,
    Object,
}

#[derive(Debug, Clone)]
enum Additional {
    Allowed,
    Forbidden,
    Schema(Box<Schema>),
}

#[derive(Debug, Clone)]
pub struct Schema {
    types: Option<Vec<Ty>>,
    enum_values: Option<Vec<Value>>,
    const_value: Option<Value>,
    properties: BTreeMap<String, Schema>,
    required: Vec<String>,
    additional: Additional,
    items: Option<Box<Schema>>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    unique_items: bool,
    min_length: Option<u64>,
    max_length: Option<u64>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    excl_minimum: Option<f64>,
    excl_maximum: Option<f64>,
    all_of: Vec<Schema>,
    any_of: Vec<Schema>,
    one_of: Vec<Schema>,
    not: Option<Box<Schema>>,
    /// `true` schema accepts anything. `false` accepts nothing.
    always: Option<bool>,
}

impl Schema {
    pub fn compile(v: &Value) -> Result<Schema, SchemaError> {
        compile(v, 0, "#")
    }

    pub fn validate(&self, instance: &Value) -> Vec<Violation> {
        let mut out = Vec::new();
        self.check(instance, "", &mut out);
        out
    }

    pub fn is_valid(&self, instance: &Value) -> bool {
        self.validate(instance).is_empty()
    }
}

fn ty_of(name: &str) -> Option<Ty> {
    Some(match name {
        "null" => Ty::Null,
        "boolean" => Ty::Bool,
        "integer" => Ty::Integer,
        "number" => Ty::Number,
        "string" => Ty::String,
        "array" => Ty::Array,
        "object" => Ty::Object,
        _ => return None,
    })
}

fn err<T>(at: &str, msg: impl Into<String>) -> Result<T, SchemaError> {
    Err(SchemaError(format!("{at}: {}", msg.into())))
}

fn count(v: &Value, at: &str, key: &str) -> Result<u64, SchemaError> {
    match v.as_u64() {
        Some(n) => Ok(n),
        None => match v.as_f64() {
            Some(f) if f >= 0.0 && f.fract() == 0.0 && f < 9.0e15 => Ok(f as u64),
            _ => err(at, format!("{key} must be a non-negative integer")),
        },
    }
}

fn number(v: &Value, at: &str, key: &str) -> Result<f64, SchemaError> {
    v.as_f64()
        .ok_or_else(|| SchemaError(format!("{at}: {key} must be a number")))
}

fn schema_list(v: &Value, depth: usize, at: &str, key: &str) -> Result<Vec<Schema>, SchemaError> {
    let arr = v.as_array().filter(|a| !a.is_empty());
    let arr = arr.ok_or_else(|| SchemaError(format!("{at}: {key} must be a non-empty array")))?;
    arr.iter()
        .enumerate()
        .map(|(i, s)| compile(s, depth + 1, &format!("{at}/{key}/{i}")))
        .collect()
}

fn compile(v: &Value, depth: usize, at: &str) -> Result<Schema, SchemaError> {
    if depth > MAX_SCHEMA_DEPTH {
        return err(at, "schema nested too deeply");
    }
    let mut s = Schema {
        types: None,
        enum_values: None,
        const_value: None,
        properties: BTreeMap::new(),
        required: Vec::new(),
        additional: Additional::Allowed,
        items: None,
        min_items: None,
        max_items: None,
        unique_items: false,
        min_length: None,
        max_length: None,
        minimum: None,
        maximum: None,
        excl_minimum: None,
        excl_maximum: None,
        all_of: Vec::new(),
        any_of: Vec::new(),
        one_of: Vec::new(),
        not: None,
        always: None,
    };
    let obj = match v {
        Value::Bool(b) => {
            s.always = Some(*b);
            return Ok(s);
        }
        Value::Object(o) => o,
        _ => return err(at, "a schema must be an object or a boolean"),
    };
    for (key, val) in obj {
        match key.as_str() {
            k if ANNOTATIONS.contains(&k) => {}
            "type" => {
                let names: Vec<&str> = match val {
                    Value::String(n) => vec![n],
                    Value::Array(a) if !a.is_empty() => {
                        a.iter().map(|x| x.as_str().unwrap_or("")).collect()
                    }
                    _ => return err(at, "type must be a string or a non-empty array of strings"),
                };
                let mut tys = Vec::new();
                for n in names {
                    tys.push(
                        ty_of(n).ok_or_else(|| SchemaError(format!("{at}: unknown type {n:?}")))?,
                    );
                }
                s.types = Some(tys);
            }
            "enum" => match val.as_array() {
                Some(a) if !a.is_empty() => s.enum_values = Some(a.to_vec()),
                _ => return err(at, "enum must be a non-empty array"),
            },
            "const" => s.const_value = Some(val.clone()),
            "properties" => {
                let props = val
                    .as_object()
                    .ok_or_else(|| SchemaError(format!("{at}: properties must be an object")))?;
                for (name, sub) in props {
                    s.properties.insert(
                        name.clone(),
                        compile(sub, depth + 1, &format!("{at}/properties/{name}"))?,
                    );
                }
            }
            "required" => {
                let arr = val
                    .as_array()
                    .ok_or_else(|| SchemaError(format!("{at}: required must be an array")))?;
                for r in arr {
                    s.required.push(
                        r.as_str()
                            .ok_or_else(|| {
                                SchemaError(format!("{at}: required entries must be strings"))
                            })?
                            .to_string(),
                    );
                }
            }
            "additionalProperties" => {
                s.additional = match val {
                    Value::Bool(true) => Additional::Allowed,
                    Value::Bool(false) => Additional::Forbidden,
                    other => Additional::Schema(Box::new(compile(
                        other,
                        depth + 1,
                        &format!("{at}/additionalProperties"),
                    )?)),
                }
            }
            "items" => s.items = Some(Box::new(compile(val, depth + 1, &format!("{at}/items"))?)),
            "minItems" => s.min_items = Some(count(val, at, key)?),
            "maxItems" => s.max_items = Some(count(val, at, key)?),
            "uniqueItems" => {
                s.unique_items = val
                    .as_bool()
                    .ok_or_else(|| SchemaError(format!("{at}: uniqueItems must be a boolean")))?
            }
            "minLength" => s.min_length = Some(count(val, at, key)?),
            "maxLength" => s.max_length = Some(count(val, at, key)?),
            "minimum" => s.minimum = Some(number(val, at, key)?),
            "maximum" => s.maximum = Some(number(val, at, key)?),
            "exclusiveMinimum" => s.excl_minimum = Some(number(val, at, key)?),
            "exclusiveMaximum" => s.excl_maximum = Some(number(val, at, key)?),
            "allOf" => s.all_of = schema_list(val, depth, at, "allOf")?,
            "anyOf" => s.any_of = schema_list(val, depth, at, "anyOf")?,
            "oneOf" => s.one_of = schema_list(val, depth, at, "oneOf")?,
            "not" => s.not = Some(Box::new(compile(val, depth + 1, &format!("{at}/not"))?)),
            other => {
                return err(
                    at,
                    format!(
                    "unsupported keyword {other:?}. Melt refuses schemas it cannot fully enforce"
                ),
                )
            }
        }
    }
    Ok(s)
}

fn matches_ty(t: Ty, v: &Value) -> bool {
    match (t, v) {
        (Ty::Null, Value::Null)
        | (Ty::Bool, Value::Bool(_))
        | (Ty::String, Value::String(_))
        | (Ty::Array, Value::Array(_))
        | (Ty::Object, Value::Object(_)) => true,
        (Ty::Integer, Value::Number(n)) => {
            n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        (Ty::Number, Value::Number(_)) => true,
        _ => false,
    }
}

/// JSON equality where 1 and 1.0 are the same number.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => a.as_f64() == b.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

fn pointer(base: &str, key: &str) -> String {
    format!("{base}/{}", key.replace('~', "~0").replace('/', "~1"))
}

impl Schema {
    fn check(&self, v: &Value, at: &str, out: &mut Vec<Violation>) {
        let mut bad = |m: String| {
            out.push(Violation {
                path: at.to_string(),
                message: m,
            })
        };
        if let Some(always) = self.always {
            if !always {
                bad("no value is allowed here".into());
            }
            return;
        }
        if let Some(tys) = &self.types {
            if !tys.iter().any(|t| matches_ty(*t, v)) {
                bad(format!(
                    "expected {}",
                    tys.iter()
                        .map(|t| format!("{t:?}").to_lowercase())
                        .collect::<Vec<_>>()
                        .join(" or ")
                ));
                return; // other checks assume the right type
            }
        }
        if let Some(e) = &self.enum_values {
            if !e.iter().any(|x| same(x, v)) {
                bad("not one of the allowed values".into());
            }
        }
        if let Some(c) = &self.const_value {
            if !same(c, v) {
                bad("does not equal the required value".into());
            }
        }
        if let Some(n) = v.as_f64().filter(|_| v.is_number()) {
            if self.minimum.is_some_and(|m| n < m) {
                bad(format!(
                    "below minimum {}",
                    self.minimum.unwrap_or_default()
                ));
            }
            if self.maximum.is_some_and(|m| n > m) {
                bad(format!(
                    "above maximum {}",
                    self.maximum.unwrap_or_default()
                ));
            }
            if self.excl_minimum.is_some_and(|m| n <= m) {
                bad(format!(
                    "not above {}",
                    self.excl_minimum.unwrap_or_default()
                ));
            }
            if self.excl_maximum.is_some_and(|m| n >= m) {
                bad(format!(
                    "not below {}",
                    self.excl_maximum.unwrap_or_default()
                ));
            }
        }
        if let Value::String(s) = v {
            let len = s.chars().count() as u64;
            if self.min_length.is_some_and(|m| len < m) {
                bad(format!(
                    "shorter than {} characters",
                    self.min_length.unwrap_or_default()
                ));
            }
            if self.max_length.is_some_and(|m| len > m) {
                bad(format!(
                    "longer than {} characters",
                    self.max_length.unwrap_or_default()
                ));
            }
        }
        if let Value::Array(items) = v {
            let n = items.len() as u64;
            if self.min_items.is_some_and(|m| n < m) {
                bad(format!(
                    "fewer than {} items",
                    self.min_items.unwrap_or_default()
                ));
            }
            if self.max_items.is_some_and(|m| n > m) {
                bad(format!(
                    "more than {} items",
                    self.max_items.unwrap_or_default()
                ));
            }
            if self.unique_items
                && items
                    .iter()
                    .enumerate()
                    .any(|(i, a)| items[..i].iter().any(|b| same(a, b)))
            {
                bad("items are not unique".into());
            }
            if let Some(item_schema) = &self.items {
                for (i, item) in items.iter().enumerate() {
                    item_schema.check(item, &format!("{at}/{i}"), out);
                }
            }
        }
        if let Value::Object(map) = v {
            for r in &self.required {
                if !map.contains_key(r) {
                    out.push(Violation {
                        path: pointer(at, r),
                        message: "required property is missing".into(),
                    });
                }
            }
            for (k, val) in map {
                match self.properties.get(k) {
                    Some(sub) => sub.check(val, &pointer(at, k), out),
                    None => match &self.additional {
                        Additional::Allowed => {}
                        Additional::Forbidden => out.push(Violation {
                            path: pointer(at, k),
                            message: "property is not allowed".into(),
                        }),
                        Additional::Schema(sub) => sub.check(val, &pointer(at, k), out),
                    },
                }
            }
        }
        for sub in &self.all_of {
            sub.check(v, at, out);
        }
        if !self.any_of.is_empty() && !self.any_of.iter().any(|s| s.is_valid(v)) {
            out.push(Violation {
                path: at.to_string(),
                message: "matches none of the anyOf schemas".into(),
            });
        }
        if !self.one_of.is_empty() {
            let n = self.one_of.iter().filter(|s| s.is_valid(v)).count();
            if n != 1 {
                out.push(Violation {
                    path: at.to_string(),
                    message: format!("matches {n} of the oneOf schemas, needs exactly one"),
                });
            }
        }
        if let Some(not) = &self.not {
            if not.is_valid(v) {
                out.push(Violation {
                    path: at.to_string(),
                    message: "matches a schema it must not match".into(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::from_str as parse;

    fn schema(s: &str) -> Schema {
        Schema::compile(&parse::<Value>(s).unwrap()).unwrap()
    }

    fn valid(s: &Schema, doc: &str) -> bool {
        s.is_valid(&parse::<Value>(doc).unwrap())
    }

    #[test]
    fn types_and_integers() {
        let s = schema(r#"{"type":"integer"}"#);
        assert!(valid(&s, "3") && valid(&s, "3.0"));
        assert!(!valid(&s, "3.5") && !valid(&s, "\"3\"") && !valid(&s, "null"));
        assert!(valid(&schema(r#"{"type":["string","null"]}"#), "null"));
        assert!(!valid(&schema(r#"{"type":"number"}"#), "true"));
    }

    #[test]
    fn objects_required_and_additional() {
        let s = schema(
            r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1},"age":{"type":"integer","minimum":0}},"additionalProperties":false}"#,
        );
        assert!(valid(&s, r#"{"name":"Ada","age":36}"#));
        let v = s.validate(&parse::<Value>(r#"{"age":-1,"extra":1}"#).unwrap());
        let paths: Vec<_> = v.iter().map(|x| x.path.as_str()).collect();
        assert!(
            paths.contains(&"/name") && paths.contains(&"/age") && paths.contains(&"/extra"),
            "{v:?}"
        );
        assert!(!valid(&s, r#"{"name":""}"#));
    }

    #[test]
    fn additional_properties_schema() {
        let s = schema(r#"{"additionalProperties":{"type":"integer"}}"#);
        assert!(valid(&s, r#"{"a":1,"b":2}"#) && !valid(&s, r#"{"a":"x"}"#));
    }

    #[test]
    fn arrays() {
        let s = schema(
            r#"{"type":"array","items":{"type":"integer"},"minItems":1,"maxItems":3,"uniqueItems":true}"#,
        );
        assert!(valid(&s, "[1,2]"));
        assert!(
            !valid(&s, "[]")
                && !valid(&s, "[1,2,3,4]")
                && !valid(&s, "[1,1]")
                && !valid(&s, "[1,\"x\"]")
        );
        assert!(!valid(&s, "[1,1.0]"), "1 and 1.0 are the same number");
        let bad = s.validate(&parse::<Value>("[1,\"x\"]").unwrap());
        assert_eq!(bad[0].path, "/1");
    }

    #[test]
    fn strings_count_characters_not_bytes() {
        let s = schema(r#"{"maxLength":2}"#);
        assert!(valid(&s, "\"é😀\"") && !valid(&s, "\"abc\""));
    }

    #[test]
    fn numeric_bounds() {
        let s = schema(r#"{"minimum":1,"maximum":5,"exclusiveMinimum":1,"exclusiveMaximum":5}"#);
        assert!(valid(&s, "2") && !valid(&s, "1") && !valid(&s, "5") && !valid(&s, "9"));
        assert!(valid(&s, "\"strings ignore numeric bounds\""));
    }

    #[test]
    fn enum_const_and_combinators() {
        assert!(
            valid(&schema(r#"{"enum":["a",1,null]}"#), "1.0")
                && !valid(&schema(r#"{"enum":["a"]}"#), "\"b\"")
        );
        assert!(valid(&schema(r#"{"const":{"x":[1]}}"#), r#"{"x":[1.0]}"#));
        let any = schema(r#"{"anyOf":[{"type":"string"},{"type":"integer"}]}"#);
        assert!(valid(&any, "\"s\"") && valid(&any, "1") && !valid(&any, "null"));
        let one = schema(r#"{"oneOf":[{"type":"integer"},{"minimum":0}]}"#);
        assert!(valid(&one, "-1") && !valid(&one, "1"), "1 matches both");
        assert!(valid(
            &schema(r#"{"allOf":[{"type":"integer"},{"minimum":2}]}"#),
            "3"
        ));
        assert!(!valid(&schema(r#"{"not":{"type":"null"}}"#), "null"));
    }

    #[test]
    fn boolean_schemas() {
        assert!(valid(&schema("true"), "1") && !valid(&schema("false"), "1"));
        let s = schema(r#"{"properties":{"x":false}}"#);
        assert!(valid(&s, "{}") && !valid(&s, r#"{"x":1}"#));
    }

    #[test]
    fn unsupported_keywords_are_refused_not_ignored() {
        for s in [
            r#"{"pattern":"^a"}"#,
            r##"{"$ref":"#/x"}"##,
            r#"{"if":{}}"#,
            r#"{"patternProperties":{}}"#,
            r#"{"properties":{"a":{"pattern":"x"}}}"#,
            r#"{"typo":1}"#,
        ] {
            let e = Schema::compile(&parse::<Value>(s).unwrap()).expect_err(s);
            assert!(e.0.contains("unsupported keyword"), "{e:?}");
        }
    }

    #[test]
    fn malformed_schemas_are_refused() {
        for s in [
            r#"{"type":"strng"}"#,
            r#"{"type":[]}"#,
            r#"{"required":"a"}"#,
            r#"{"minLength":-1}"#,
            r#"{"enum":[]}"#,
            r#"{"allOf":[]}"#,
            "3",
            r#"{"minimum":"x"}"#,
        ] {
            assert!(Schema::compile(&parse::<Value>(s).unwrap()).is_err(), "{s}");
        }
    }

    #[test]
    fn annotations_are_accepted() {
        assert!(valid(
            &schema(
                r#"{"$schema":"x","title":"t","description":"d","default":1,"examples":[1],"format":"email","type":"string"}"#
            ),
            "\"a\""
        ));
    }

    #[test]
    fn schema_depth_is_bounded() {
        let mut s = String::from("true");
        for _ in 0..40 {
            s = format!("{{\"not\":{s}}}");
        }
        assert!(Schema::compile(&parse::<Value>(&s).unwrap()).is_err());
    }

    #[test]
    fn paths_escape_pointer_characters() {
        let s = schema(r#"{"properties":{"a/b":{"type":"integer"}}}"#);
        assert_eq!(
            s.validate(&parse::<Value>(r#"{"a/b":"x"}"#).unwrap())[0].path,
            "/a~1b"
        );
    }
}
