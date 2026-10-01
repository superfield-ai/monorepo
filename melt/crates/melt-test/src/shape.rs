//! The shape of a JSON document: which paths exist and which types each path holds. Two responses with the same
//! shape are interchangeable for a test, whatever their values.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Path to the set of type names seen there. Object keys join with `.`, arrays add `[]`, and the root is `$`.
pub type Shape = BTreeMap<String, BTreeSet<String>>;

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn escape_key(key: &str) -> String {
    key.replace('%', "%25")
        .replace('.', "%2E")
        .replace('[', "%5B")
        .replace(']', "%5D")
}

fn walk(v: &Value, path: &str, out: &mut Shape) {
    out.entry(path.to_string())
        .or_default()
        .insert(kind(v).to_string());
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                walk(child, &format!("{path}.{}", escape_key(k)), out);
            }
        }
        Value::Array(a) => {
            for child in a {
                walk(child, &format!("{path}[]"), out);
            }
        }
        _ => {}
    }
}

pub fn shape_of(v: &Value) -> Shape {
    let mut out = Shape::new();
    walk(v, "$", &mut out);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drift {
    /// A path the fixture has is gone from the live response. Breaking.
    Removed(String),
    /// A path holds different types than recorded. Breaking.
    TypeChanged {
        path: String,
        was: Vec<String>,
        now: Vec<String>,
    },
    /// A new path appeared. Not breaking, but the fixture is out of date.
    Added(String),
    /// The status code differs.
    Status { was: u16, now: u16 },
}

impl Drift {
    pub fn breaking(&self) -> bool {
        !matches!(self, Drift::Added(_))
    }
}

/// What changed from `recorded` to `live`. Empty means the shapes agree.
pub fn drift(recorded: &Shape, live: &Shape) -> Vec<Drift> {
    let mut out = Vec::new();
    for (path, was) in recorded {
        match live.get(path) {
            None if !hidden_by_empty_array(path, live) => out.push(Drift::Removed(path.clone())),
            None => {}
            Some(now) if now != was => out.push(Drift::TypeChanged {
                path: path.clone(),
                was: was.iter().cloned().collect(),
                now: now.iter().cloned().collect(),
            }),
            Some(_) => {}
        }
    }
    for path in live.keys().filter(|p| !recorded.contains_key(*p)) {
        out.push(Drift::Added(path.clone()));
    }
    out
}

fn hidden_by_empty_array(path: &str, live: &Shape) -> bool {
    path.match_indices("[]").any(|(index, _)| {
        let parent = &path[..index];
        let item = &path[..index + 2];
        live.get(parent)
            .is_some_and(|types| types.contains("array"))
            && !live.contains_key(item)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn types(s: &Shape, p: &str) -> Vec<String> {
        s[p].iter().cloned().collect()
    }

    #[test]
    fn shapes_list_every_path_with_its_types() {
        let s = shape_of(
            &json!({"id": 1, "name": "a", "tags": ["x", "y"], "owner": {"id": 2, "email": null}, "ok": true}),
        );
        assert_eq!(types(&s, "$"), ["object"]);
        assert_eq!(types(&s, "$.id"), ["number"]);
        assert_eq!(types(&s, "$.tags"), ["array"]);
        assert_eq!(types(&s, "$.tags[]"), ["string"]);
        assert_eq!(types(&s, "$.owner.email"), ["null"]);
        assert_eq!(types(&s, "$.ok"), ["bool"]);
        assert_eq!(s.len(), 9);
    }

    #[test]
    fn an_array_of_mixed_items_unions_their_types_and_an_empty_array_adds_no_item_path() {
        let s = shape_of(&json!({"a": [1, "x", null], "e": []}));
        assert_eq!(types(&s, "$.a[]"), ["null", "number", "string"]);
        assert!(!s.contains_key("$.e[]"));
        let items = shape_of(&json!([{"k": 1}, {"k": 2, "z": true}]));
        assert!(items.contains_key("$[].z") && items.contains_key("$[].k"));
    }

    #[test]
    fn values_do_not_matter_only_shape_does() {
        assert_eq!(
            shape_of(&json!({"a": 1, "b": "x"})),
            shape_of(&json!({"b": "other", "a": 99}))
        );
    }

    #[test]
    fn drift_names_removed_changed_and_added_paths() {
        let recorded = shape_of(&json!({"id": 1, "name": "a", "gone": true, "n": 5}));
        let live = shape_of(&json!({"id": "1", "name": "b", "n": null, "fresh": 1}));
        let d = drift(&recorded, &live);
        assert!(d.contains(&Drift::Removed("$.gone".into())));
        assert!(d.contains(&Drift::TypeChanged {
            path: "$.id".into(),
            was: vec!["number".into()],
            now: vec!["string".into()]
        }));
        assert!(d.contains(&Drift::TypeChanged {
            path: "$.n".into(),
            was: vec!["number".into()],
            now: vec!["null".into()]
        }));
        assert!(d.contains(&Drift::Added("$.fresh".into())));
        assert_eq!(d.len(), 4);
        assert_eq!(d.iter().filter(|x| x.breaking()).count(), 3);
        assert!(drift(&recorded, &recorded).is_empty());
    }

    #[test]
    fn a_field_that_became_nullable_is_a_change() {
        let d = drift(
            &shape_of(&json!({"a": "x"})),
            &shape_of(&json!({"a": null})),
        );
        assert_eq!(d.len(), 1);
        let d = drift(
            &shape_of(&json!([{"a": "x"}])),
            &shape_of(&json!([{"a": "x"}, {"a": null}])),
        );
        assert!(matches!(&d[0], Drift::TypeChanged { path, .. } if path == "$[].a"));
    }

    #[test]
    fn empty_live_array_does_not_claim_its_item_shape_was_removed() {
        let recorded = shape_of(&json!({"items": [{"id": 1, "tags": ["x"]}]}));
        let empty_items = shape_of(&json!({"items": []}));
        assert!(drift(&recorded, &empty_items).is_empty());
        let empty_nested = shape_of(&json!({"items": [{"id": 1, "tags": []}]}));
        assert!(drift(&recorded, &empty_nested).is_empty());
        let removed_field = shape_of(&json!({"items": [{"tags": ["x"]}]}));
        assert!(drift(&recorded, &removed_field).contains(&Drift::Removed("$.items[].id".into())));
    }

    #[test]
    fn object_key_delimiters_cannot_collide_with_nested_paths() {
        let shape = shape_of(&json!({
            "a.b": 1,
            "a": {"b": true},
            "tags[]": "literal",
            "tags": ["item"],
            "a%2Eb": null
        }));
        assert_eq!(types(&shape, "$.a%2Eb"), ["number"]);
        assert_eq!(types(&shape, "$.a.b"), ["bool"]);
        assert_eq!(types(&shape, "$.tags%5B%5D"), ["string"]);
        assert_eq!(types(&shape, "$.tags[]"), ["string"]);
        assert_eq!(types(&shape, "$.a%252Eb"), ["null"]);
    }
}
