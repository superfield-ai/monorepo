//! Reads `docs/blueprint/conformance.yaml`. One entry per line, so no YAML parser is needed.
//! Line shape: `- {hash: <h>, id: <ID>, kind: <k>, status: <s>, note: "<n>"}`.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Framework,
    Scaffold,
    Lint,
    App,
    Deviation,
    NotApplicable,
    Pending,
}

impl Status {
    fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "framework" => Status::Framework,
            "scaffold" => Status::Scaffold,
            "lint" => Status::Lint,
            "app" => Status::App,
            "deviation" => Status::Deviation,
            "n/a" => Status::NotApplicable,
            "pending" => Status::Pending,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Status::Framework => "framework",
            Status::Scaffold => "scaffold",
            Status::Lint => "lint",
            Status::App => "app",
            Status::Deviation => "deviation",
            Status::NotApplicable => "n/a",
            Status::Pending => "pending",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub hash: String,
    pub id: String,
    pub status: Status,
    pub note: String,
    pub line: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("{key}: ");
    let start = body.find(&marker)? + marker.len();
    let rest = &body[start..];
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        Some(&quoted[..end])
    } else {
        let end = rest.find(',').or_else(|| rest.find('}'))?;
        Some(rest[..end].trim())
    }
}

pub fn parse(text: &str) -> Result<Vec<Entry>, ParseError> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let t = raw.trim();
        if !t.starts_with("- {") {
            continue;
        }
        let err = |m: &str| ParseError {
            line,
            message: m.to_string(),
        };
        let hash = field(t, "hash").ok_or_else(|| err("missing hash"))?;
        let id = field(t, "id").ok_or_else(|| err("missing id"))?;
        let status = field(t, "status").ok_or_else(|| err("missing status"))?;
        let status = Status::parse(status).ok_or_else(|| err("unknown status"))?;
        let note = field(t, "note").unwrap_or("");
        out.push(Entry {
            hash: hash.into(),
            id: id.into(),
            status,
            note: note.into(),
            line,
        });
    }
    Ok(out)
}

/// Problems that fail `melt check` regardless of pending count.
pub fn problems(entries: &[Entry]) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for e in entries {
        if let Some(first) = seen.insert(&e.hash, e.line) {
            found.push(format!("line {}: {} duplicates line {first}", e.line, e.id));
        }
        let needs_note = matches!(e.status, Status::Deviation | Status::NotApplicable);
        if needs_note && e.note.trim().is_empty() {
            found.push(format!(
                "line {}: {} is {} and needs a note",
                e.line,
                e.id,
                e.status.name()
            ));
        }
    }
    found
}

pub fn counts(entries: &[Entry]) -> BTreeMap<Status, usize> {
    let mut m = BTreeMap::new();
    for e in entries {
        *m.entry(e.status).or_insert(0) += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"rules:
- {hash: aaa, id: ARCH-T-001, kind: threat, status: pending, note: ""}
- {hash: bbb, id: ARCH-T-002, kind: threat, status: deviation, note: "own reason"}
- {hash: ccc, id: ARCH-T-003, kind: threat, status: n/a, note: ""}
"#;

    #[test]
    fn parses_entries() {
        let e = parse(SAMPLE).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!(e[1].status, Status::Deviation);
        assert_eq!(e[1].note, "own reason");
        assert_eq!(e[0].line, 2);
    }

    #[test]
    fn rejects_unknown_status() {
        let bad = "- {hash: a, id: X, kind: k, status: maybe, note: \"\"}\n";
        assert_eq!(parse(bad).unwrap_err().message, "unknown status");
    }

    #[test]
    fn flags_missing_note_and_duplicates() {
        let e = parse(SAMPLE).unwrap();
        let p = problems(&e);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("ARCH-T-003"));
        let dup = format!(
            "{SAMPLE}- {{hash: aaa, id: ARCH-T-009, kind: threat, status: app, note: \"\"}}\n"
        );
        assert!(problems(&parse(&dup).unwrap())
            .iter()
            .any(|m| m.contains("duplicates")));
    }

    #[test]
    fn counts_by_status() {
        let c = counts(&parse(SAMPLE).unwrap());
        assert_eq!(c[&Status::Pending], 1);
    }
}
