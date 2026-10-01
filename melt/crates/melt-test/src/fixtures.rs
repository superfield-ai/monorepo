//! Golden fixtures: responses recorded from live traffic, kept as small JSON files (TEST-C-003, C-019, C-025).
//!
//! Recording keeps only what a test needs. Headers pass an allowlist, so an `Authorization` or `Set-Cookie` header
//! never reaches disk. The body passes the telemetry scrubber (emails, card and SSN patterns, bearer tokens, and
//! sensitive keys). The URL loses its credentials, query, and fragment. The shape is taken from the scrubbed body.

use crate::shape::{drift, shape_of, Drift, Shape};
use melt_telemetry::scrub::{scrub_str, scrub_value};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const FORMAT: u64 = 2;
pub const MAX_BODY: usize = 1 << 20;
pub const MAX_AGE_DAYS: u64 = 30;
const DAY: u64 = 86_400;
/// Response headers worth keeping. Everything else, including every credential, is dropped.
pub const HEADER_ALLOWLIST: &[&str] = &[
    "content-type",
    "date",
    "etag",
    "cache-control",
    "retry-after",
    "link",
];

/// A live response as the recorder sees it.
pub struct Recorded {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fixture {
    pub name: String,
    pub source: String,
    pub recorded_at: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// The scrubbed body.
    pub body: Value,
    pub shape: Shape,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// The URL without credentials, query, or fragment.
pub fn safe_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let rest = rest.rsplit_once('@').map_or(rest, |(_, tail)| tail);
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let rest = &rest[..end];
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    format!("{scheme}://{authority}{path}")
}

fn scrub_stably(value: &Value) -> Result<Value, String> {
    let mut current = value.clone();
    for _ in 0..8 {
        let next = scrub_value(&current);
        if next == current {
            return Ok(current);
        }
        current = next;
    }
    Err("the value could not be scrubbed to a stable form".into())
}

fn parse_body(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(bytes).map_err(|_| "the response body is not JSON".to_string())
}

/// Turn a live response into a fixture.
pub fn record(name: &str, source: &str, live: &Recorded, now: u64) -> Result<Fixture, String> {
    if !valid_name(name) {
        return Err("a fixture name is lowercase letters, digits, dashes, and underscores, starting with a letter".into());
    }
    if live.body.len() > MAX_BODY {
        return Err("the response body is over 1 MiB, which is too large for a fixture".into());
    }
    let raw = parse_body(&live.body)?;
    let body = scrub_stably(&raw)?;
    let headers = live
        .headers
        .iter()
        .filter(|(k, _)| HEADER_ALLOWLIST.contains(&k.to_ascii_lowercase().as_str()))
        .map(|(k, v)| {
            let value = scrub_stably(&Value::String(v.clone()))?;
            Ok((
                k.to_ascii_lowercase(),
                value.as_str().unwrap_or("").to_string(),
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Fixture {
        name: name.into(),
        source: safe_url(source),
        recorded_at: now,
        status: live.status,
        headers,
        shape: shape_of(&body),
        body,
    })
}

impl Fixture {
    pub fn to_json(&self) -> Value {
        let headers: Vec<Value> = self.headers.iter().map(|(k, v)| json!([k, v])).collect();
        let shape: Map<String, Value> = self
            .shape
            .iter()
            .map(|(p, t)| {
                (
                    p.clone(),
                    Value::Array(t.iter().map(|x| Value::String(x.clone())).collect()),
                )
            })
            .collect();
        json!({
            "melt_fixture": FORMAT, "name": self.name, "source": self.source, "recorded_at": self.recorded_at,
            "status": self.status, "headers": headers, "body": self.body, "shape": shape,
        })
    }

    pub fn from_json(v: &Value) -> Result<Fixture, String> {
        let version = v.get("melt_fixture").and_then(Value::as_u64);
        if !matches!(version, Some(1 | FORMAT)) {
            return Err("not a melt fixture of this format".into());
        }
        let text = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(String::from)
                .ok_or_else(|| format!("missing {k}"))
        };
        let name = text("name")?;
        if !valid_name(&name) {
            return Err("the fixture name is not valid".into());
        }
        let status = v
            .get("status")
            .and_then(Value::as_u64)
            .filter(|s| (100..=599).contains(s))
            .ok_or("bad status")? as u16;
        let headers = if version == Some(1) {
            v.get("headers")
                .and_then(Value::as_object)
                .ok_or("missing headers")?
                .iter()
                .map(|(k, val)| {
                    val.as_str()
                        .map(|s| (k.clone(), s.to_string()))
                        .ok_or("a header value is not text")
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            v.get("headers")
                .and_then(Value::as_array)
                .ok_or("missing headers")?
                .iter()
                .map(|pair| {
                    let fields = pair
                        .as_array()
                        .filter(|fields| fields.len() == 2)
                        .ok_or("a header must be a name and value pair")?;
                    Ok((
                        fields[0]
                            .as_str()
                            .ok_or("a header name is not text")?
                            .to_string(),
                        fields[1]
                            .as_str()
                            .ok_or("a header value is not text")?
                            .to_string(),
                    ))
                })
                .collect::<Result<Vec<_>, &str>>()?
        };
        let mut shape = Shape::new();
        for (path, types) in v
            .get("shape")
            .and_then(Value::as_object)
            .ok_or("missing shape")?
        {
            let set: BTreeSet<String> = types
                .as_array()
                .ok_or("a shape entry is not a list")?
                .iter()
                .map(|t| {
                    t.as_str()
                        .map(String::from)
                        .ok_or("a shape type is not text")
                })
                .collect::<Result<_, _>>()?;
            shape.insert(path.clone(), set);
        }
        Ok(Fixture {
            name,
            source: text("source")?,
            recorded_at: v
                .get("recorded_at")
                .and_then(Value::as_u64)
                .ok_or("missing recorded_at")?,
            status,
            headers,
            body: v.get("body").cloned().ok_or("missing body")?,
            shape,
        })
    }

    /// What the live API says now, compared with what was recorded.
    pub fn drift_against(&self, live: &Recorded) -> Result<Vec<Drift>, String> {
        let mut out = Vec::new();
        if live.status != self.status {
            out.push(Drift::Status {
                was: self.status,
                now: live.status,
            });
        }
        out.extend(drift(&self.shape, &shape_of(&parse_body(&live.body)?)));
        Ok(out)
    }

    pub fn age_days(&self, now: u64) -> u64 {
        now.saturating_sub(self.recorded_at) / DAY
    }

    /// Write to `dir/<name>.json` by writing a temporary file and renaming it, so a reader never sees half a fixture.
    pub fn write(&self, dir: &Path) -> Result<PathBuf, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}.json", self.name));
        let tmp = dir.join(format!(".{}.tmp", self.name));
        let text = serde_json::to_string_pretty(&self.to_json()).map_err(|e| e.to_string())?;
        fs::write(&tmp, text + "\n").map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(path)
    }

    pub fn load(path: &Path) -> Result<Fixture, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("cannot read: {e}"))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("not JSON: {e}"))?;
        let f = Fixture::from_json(&v)?;
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if f.name != stem {
            return Err(format!(
                "the name {:?} does not match the file name",
                f.name
            ));
        }
        Ok(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub file: String,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.file, self.message)
    }
}

/// Check every fixture in `dir`: it loads, its name matches its file, it is at most `max_age_days` old, it is not
/// dated in the future, and it holds nothing the scrubber would remove. A directory with no fixtures is a problem too.
pub fn check_dir(dir: &Path, now: u64, max_age_days: u64) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect(),
        Err(_) => {
            return vec![Problem {
                file: dir.display().to_string(),
                message: "the fixtures directory cannot be read".into(),
            }]
        }
    };
    files.sort();
    if files.is_empty() {
        problems.push(Problem {
            file: dir.display().to_string(),
            message: "no fixtures are recorded".into(),
        });
    }
    for path in files {
        let file = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        let mut bad = |m: String| {
            problems.push(Problem {
                file: file.clone(),
                message: m,
            })
        };
        let fixture = match Fixture::load(&path) {
            Ok(f) => f,
            Err(e) => {
                bad(e);
                continue;
            }
        };
        if fixture.recorded_at > now + 300 {
            bad("recorded in the future".into());
        } else if now.saturating_sub(fixture.recorded_at) > max_age_days * DAY {
            let age = now
                .saturating_sub(fixture.recorded_at)
                .saturating_add(DAY - 1)
                / DAY;
            bad(format!(
                "recorded {} days ago, so it is stale (the limit is {max_age_days})",
                age
            ));
        }
        if scrub_value(&fixture.body) != fixture.body {
            bad("the body holds data the scrubber removes, such as an email or a token".into());
        }
        if fixture
            .headers
            .iter()
            .any(|(k, _)| !HEADER_ALLOWLIST.contains(&k.as_str()))
        {
            bad("a header outside the allowlist was recorded".into());
        }
        if fixture.headers.iter().any(|(_, v)| scrub_str(v) != *v) {
            bad("a header holds data the scrubber removes".into());
        }
    }
    problems
}

/// Fixtures served back to a test in place of a live API.
pub struct Replay {
    fixtures: Vec<Fixture>,
}

impl Replay {
    pub fn load(dir: &Path, now: u64) -> Result<Replay, String> {
        let problems = check_dir(dir, now, MAX_AGE_DAYS);
        if !problems.is_empty() {
            return Err(problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "));
        }
        let mut fixtures = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
            if entry.path().extension().is_some_and(|x| x == "json") {
                fixtures.push(
                    Fixture::load(&entry.path())
                        .map_err(|e| format!("{}: {e}", entry.path().display()))?,
                );
            }
        }
        Ok(Replay { fixtures })
    }

    pub fn get(&self, name: &str) -> Option<&Fixture> {
        self.fixtures.iter().find(|f| f.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        let mut n: Vec<&str> = self.fixtures.iter().map(|f| f.name.as_str()).collect();
        n.sort_unstable();
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn live(status: u16, headers: &[(&str, &str)], body: &str) -> Recorded {
        Recorded {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("melt-fixtures-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn sample(name: &str, at: u64) -> Fixture {
        record(
            name,
            "https://api.example.com/v1/users",
            &live(
                200,
                &[("Content-Type", "application/json")],
                r#"{"id":1,"name":"ada"}"#,
            ),
            at,
        )
        .unwrap()
    }

    #[test]
    fn recording_keeps_allowed_headers_only_and_lowercases_them() {
        let f = record(
            "users",
            "https://api.example.com/v1/users",
            &live(
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Authorization", "Bearer s3cret"),
                    ("Set-Cookie", "sid=abc"),
                    ("ETag", "\"x\""),
                    ("X-Api-Key", "k"),
                    (
                        "Link",
                        "<https://api.example.com/next?access_token=supersecret>; rel=next",
                    ),
                ],
                "{}",
            ),
            NOW,
        )
        .unwrap();
        assert!(f
            .headers
            .contains(&("content-type".into(), "application/json".into())));
        assert!(f.headers.contains(&("etag".into(), "\"x\"".into())));
        let dump = f.to_json().to_string();
        for leak in [
            "s3cret",
            "sid=abc",
            "X-Api-Key",
            "authorization",
            "supersecret",
        ] {
            assert!(
                !dump
                    .to_ascii_lowercase()
                    .contains(&leak.to_ascii_lowercase()),
                "{leak}"
            );
        }
    }

    #[test]
    fn the_source_url_loses_credentials_query_and_fragment() {
        let f = record(
            "u",
            "https://bob:pw@api.example.com/v1/x?token=secret#frag",
            &live(200, &[], "{}"),
            NOW,
        )
        .unwrap();
        assert_eq!(f.source, "https://api.example.com/v1/x");
        assert_eq!(safe_url("http://h?x=1"), "http://h");
        assert_eq!(safe_url("http://h/p"), "http://h/p");
        assert_eq!(safe_url("https://user:p#ss@host/x"), "https://host/x");
        assert_eq!(safe_url("https://user:pa/ss@host/x"), "https://host/x");
    }

    #[test]
    fn the_body_and_shape_are_both_scrubbed() {
        let f = record(
            "u",
            "https://a/b",
            &live(200, &[], r#"{"id":7,"email":"ada@example.com","note":"call ada@example.com","password":12345,"ok":true,"ada@example.com":"secret"}"#),
            NOW,
        )
        .unwrap();
        let dump = f.body.to_string();
        assert!(
            !dump.contains("ada@example.com") && !dump.contains("12345"),
            "{dump}"
        );
        assert!(!format!("{:?}", f.shape).contains("ada@example.com"));
        assert_eq!(f.shape, shape_of(&f.body));
        assert_eq!(f.shape["$.password"].iter().collect::<Vec<_>>(), ["string"]);
        assert_eq!(f.shape["$.id"].iter().collect::<Vec<_>>(), ["number"]);
    }

    #[test]
    fn bad_names_bodies_and_sizes_are_refused() {
        let ok = live(200, &[], "{}");
        for bad in ["", "Upper", "1x", "a b", "../x", "a/b", &"x".repeat(101)] {
            assert!(record(bad, "https://a", &ok, NOW).is_err(), "{bad}");
        }
        assert!(record("n", "https://a", &live(200, &[], "not json"), NOW)
            .unwrap_err()
            .contains("not JSON"));
        let big = format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_BODY));
        assert!(record("n", "https://a", &live(200, &[], &big), NOW)
            .unwrap_err()
            .contains("1 MiB"));
        let over_by_one = format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_BODY - 7));
        assert_eq!(over_by_one.len(), MAX_BODY + 1);
        assert!(
            record("n", "https://a", &live(200, &[], &over_by_one), NOW).is_err(),
            "one byte over is refused"
        );
        let edge = format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_BODY - 8));
        assert_eq!(edge.len(), MAX_BODY);
        assert!(
            record("n", "https://a", &live(200, &[], &edge), NOW).is_ok(),
            "exactly the limit is fine"
        );
    }

    #[test]
    fn a_fixture_round_trips_through_its_file() {
        let dir = scratch("roundtrip");
        let f = sample("users", NOW);
        let path = f.write(&dir).unwrap();
        assert_eq!(path, dir.join("users.json"));
        assert_eq!(Fixture::load(&path).unwrap(), f);
        // Writing again replaces it and leaves no temporary file.
        sample("users", NOW + 5).write(&dir).unwrap();
        assert_eq!(Fixture::load(&path).unwrap().recorded_at, NOW + 5);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_headers_keep_their_order_and_values() {
        let fixture = record(
            "links",
            "https://api.example.com",
            &live(
                200,
                &[
                    ("Link", "</first>; rel=next"),
                    ("Link", "</second>; rel=last"),
                ],
                "{}",
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(Fixture::from_json(&fixture.to_json()).unwrap(), fixture);
        assert_eq!(fixture.headers.len(), 2);
        assert_eq!(fixture.headers[0].1, "</first>; rel=next");
        assert_eq!(fixture.headers[1].1, "</second>; rel=last");
    }

    #[test]
    fn a_fixture_older_than_thirty_days_is_stale_and_exactly_thirty_is_not() {
        let dir = scratch("stale");
        sample("edge", NOW - 30 * DAY).write(&dir).unwrap();
        assert_eq!(
            check_dir(&dir, NOW, MAX_AGE_DAYS),
            vec![],
            "exactly 30 days is allowed"
        );
        sample("edge", NOW - 30 * DAY - 1).write(&dir).unwrap();
        let p = check_dir(&dir, NOW, MAX_AGE_DAYS);
        assert_eq!(p.len(), 1);
        assert!(p[0].message.contains("stale"), "{p:?}");
        assert!(p[0].message.contains("31 days"), "{p:?}");
        sample("edge", NOW - DAY).write(&dir).unwrap();
        assert_eq!(check_dir(&dir, NOW, MAX_AGE_DAYS), vec![]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fixture_from_the_future_is_refused_with_a_small_allowance_for_clock_skew() {
        let dir = scratch("future");
        sample("soon", NOW + 300).write(&dir).unwrap();
        assert_eq!(check_dir(&dir, NOW, MAX_AGE_DAYS), vec![]);
        sample("soon", NOW + 301).write(&dir).unwrap();
        assert!(check_dir(&dir, NOW, MAX_AGE_DAYS)[0]
            .message
            .contains("future"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_dir_reports_each_kind_of_damage_once_by_file() {
        let dir = scratch("damage");
        sample("good", NOW).write(&dir).unwrap();
        fs::write(dir.join("broken.json"), "{").unwrap();
        fs::write(dir.join("other.json"), r#"{"melt_fixture":3}"#).unwrap();
        // A fixture filed under the wrong name.
        let mut renamed = sample("real-name", NOW).to_json();
        renamed["name"] = json!("real-name");
        fs::write(dir.join("wrong-file.json"), renamed.to_string()).unwrap();
        // A hand-edited fixture that reintroduced an email and a credential header.
        let mut dirty = sample("dirty", NOW).to_json();
        dirty["body"]["contact"] = json!("ada@example.com");
        dirty["headers"]
            .as_array_mut()
            .unwrap()
            .push(json!(["authorization", "Bearer x"]));
        fs::write(dir.join("dirty.json"), dirty.to_string()).unwrap();
        fs::write(dir.join("notes.txt"), "not a fixture").unwrap();
        let p = check_dir(&dir, NOW, MAX_AGE_DAYS);
        let by = |f: &str| {
            p.iter()
                .filter(|x| x.file == f)
                .map(|x| x.message.clone())
                .collect::<Vec<_>>()
        };
        assert!(by("broken.json")[0].contains("not JSON"));
        assert!(by("other.json")[0].contains("not a melt fixture"));
        assert!(by("wrong-file.json")[0].contains("does not match the file name"));
        let dirty_problems = by("dirty.json");
        assert_eq!(dirty_problems.len(), 3, "{dirty_problems:?}");
        assert!(
            dirty_problems.iter().any(|m| m.contains("scrubber"))
                && dirty_problems.iter().any(|m| m.contains("allowlist"))
        );
        assert!(by("good.json").is_empty() && by("notes.txt").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_or_missing_directory_is_a_problem() {
        let dir = scratch("empty");
        fs::create_dir_all(&dir).unwrap();
        assert!(check_dir(&dir, NOW, MAX_AGE_DAYS)[0]
            .message
            .contains("no fixtures"));
        let _ = fs::remove_dir_all(&dir);
        assert!(check_dir(&dir, NOW, MAX_AGE_DAYS)[0]
            .message
            .contains("cannot be read"));
    }

    #[test]
    fn drift_against_a_live_response_names_what_changed() {
        let f = sample("users", NOW);
        assert_eq!(
            f.drift_against(&live(200, &[], r#"{"id":2,"name":"bob"}"#))
                .unwrap(),
            vec![]
        );
        let d = f
            .drift_against(&live(500, &[], r#"{"id":"2","extra":true}"#))
            .unwrap();
        assert!(d.contains(&Drift::Status { was: 200, now: 500 }));
        assert!(d.contains(&Drift::Removed("$.name".into())));
        assert!(d
            .iter()
            .any(|x| matches!(x, Drift::TypeChanged { path, .. } if path == "$.id")));
        assert!(d.contains(&Drift::Added("$.extra".into())));
        assert!(f.drift_against(&live(200, &[], "<html>")).is_err());
    }

    #[test]
    fn age_is_counted_in_whole_days_and_never_underflows() {
        let f = sample("a", NOW);
        assert_eq!(f.age_days(NOW), 0);
        assert_eq!(f.age_days(NOW + DAY - 1), 0);
        assert_eq!(f.age_days(NOW + 3 * DAY), 3);
        assert_eq!(f.age_days(NOW - 100), 0);
    }

    #[test]
    fn replay_serves_the_stored_body_exactly_by_name() {
        let dir = scratch("replay");
        sample("users", NOW).write(&dir).unwrap();
        sample("orders", NOW).write(&dir).unwrap();
        let r = Replay::load(&dir, NOW).unwrap();
        assert_eq!(r.names(), ["orders", "users"]);
        assert_eq!(
            r.get("users").unwrap().body,
            json!({"id": 1, "name": "ada"})
        );
        assert!(r.get("nope").is_none());
        fs::write(dir.join("bad.json"), "{").unwrap();
        assert!(
            Replay::load(&dir, NOW).is_err(),
            "a damaged fixture is loud, never skipped"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_refuses_stale_and_unscrubbed_fixtures() {
        let dir = scratch("replay-policy");
        sample("stale", NOW - (MAX_AGE_DAYS + 1) * DAY)
            .write(&dir)
            .unwrap();
        assert!(Replay::load(&dir, NOW).is_err());
        fs::remove_dir_all(&dir).unwrap();

        let dir = scratch("replay-pii");
        let mut fixture = sample("pii", NOW);
        fixture.body = json!({"email": "ada@example.com"});
        fixture.write(&dir).unwrap();
        assert!(Replay::load(&dir, NOW).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stored_status_must_be_a_real_http_status() {
        let mut v = sample("s", NOW).to_json();
        for (status, ok) in [
            (99, false),
            (100, true),
            (599, true),
            (600, false),
            (0, false),
        ] {
            v["status"] = json!(status);
            assert_eq!(Fixture::from_json(&v).is_ok(), ok, "{status}");
        }
    }
}
