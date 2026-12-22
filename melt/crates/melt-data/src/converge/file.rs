//! The schema file: what it may hold, checked before any database work.
//!
//! ```json
//! {"version": 3, "include": ["melt-queue"], "statements": ["CREATE TABLE ledger (id BIGINT PRIMARY KEY)"]}
//! ```
//!
//! A statement is a `CREATE` of a table, index, view, function, procedure, trigger or sequence, or a `GRANT` of
//! privileges on one of them. Nothing else passes: no `ALTER`, no `DROP`, no data statement, no `CONCURRENTLY`,
//! and no object kind the comparison does not cover.

use super::{Error, Schema};

/// A crate's layer-two statements, by the name a schema file's `include` gives it, such as `melt-auth/password`.
pub type Includes<'a> = &'a dyn Fn(&str) -> Option<&'static [&'static str]>;

/// The words and punctuation of `sql` outside comments, literals and dollar-quoted bodies, upper-cased, split
/// at each top-level `;`. A literal becomes the token `?`. A quoted name stays as written, quotes included, so it
/// never reads as a keyword.
fn tokens(sql: &str) -> Result<Vec<Vec<String>>, &'static str> {
    let b = sql.as_bytes();
    let mut statements: Vec<Vec<String>> = vec![Vec::new()];
    let mut i = 0;
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        let last = statements.len() - 1;
        if c == b'-' && next == Some(b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && next == Some(b'*') {
            let mut depth = 1;
            i += 2;
            while depth > 0 {
                match (b.get(i), b.get(i + 1)) {
                    (None, _) => return Err("an unterminated comment"),
                    (Some(b'*'), Some(b'/')) => (depth, i) = (depth - 1, i + 2),
                    (Some(b'/'), Some(b'*')) => (depth, i) = (depth + 1, i + 2),
                    _ => i += 1,
                }
            }
        } else if c == b'\'' || c == b'"' {
            // An `E'...'` string escapes with a backslash.
            let escapes = c == b'\''
                && i > 0
                && matches!(b[i - 1], b'e' | b'E')
                && (i < 2 || !word(b[i - 2]));
            let start = i;
            i += 1;
            loop {
                match b.get(i) {
                    None => return Err("an unterminated quote"),
                    Some(b'\\') if escapes => i += 2,
                    Some(&q) if q == c && b.get(i + 1) == Some(&c) => i += 2,
                    Some(&q) if q == c => break,
                    _ => i += 1,
                }
            }
            i += 1;
            statements[last].push(if c == b'"' {
                sql[start..i].into()
            } else {
                "?".into()
            });
        } else if c == b'$' && next.is_some_and(|n| n == b'$' || word(n) && !n.is_ascii_digit()) {
            let end = i + 1 + b[i + 1..].iter().position(|&x| !word(x)).unwrap_or(0);
            if b.get(end) != Some(&b'$') {
                return Err("an unterminated dollar quote");
            }
            let tag = &sql[i..=end];
            let Some(close) = sql[end + 1..].find(tag) else {
                return Err("an unterminated dollar quote");
            };
            i = end + 1 + close + tag.len();
            statements[last].push("?".into());
        } else if word(c) {
            let start = i;
            while i < b.len() && (word(b[i]) || b[i] == b'$') {
                i += 1;
            }
            statements[last].push(sql[start..i].to_ascii_uppercase());
        } else {
            if c == b';' {
                statements.push(Vec::new());
            } else if !c.is_ascii_whitespace() {
                statements[last].push((c as char).to_string());
            }
            i += 1;
        }
    }
    statements.retain(|s| !s.is_empty());
    Ok(statements)
}

/// The words that are not inside parentheses.
fn top_level(words: &[String]) -> Vec<&str> {
    let mut depth = 0;
    let mut out = Vec::new();
    for w in words {
        match w.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            w if depth == 0 => out.push(w),
            _ => {}
        }
    }
    out
}

fn check_one(words: &[String]) -> Result<(), String> {
    let top = top_level(words);
    let first = top.first().copied().unwrap_or("");
    for (bad, why) in [
        (
            "ALTER",
            "state the wanted object in its CREATE, and the migration changes the live one",
        ),
        (
            "DROP",
            "leave the object out of the file, and the migration removes it when it holds no data",
        ),
        ("CONCURRENTLY", "the migration runs in one transaction"),
    ] {
        if words.iter().any(|w| w == bad) {
            return Err(format!("{bad} is refused: {why}"));
        }
    }
    match first {
        "CREATE" => {
            let mut rest = &top[1..];
            if rest.starts_with(&["OR", "REPLACE"]) {
                rest = &rest[2..];
            }
            if rest.first() == Some(&"UNIQUE") {
                rest = &rest[1..];
            }
            match rest.first().copied().unwrap_or("") {
                "TABLE" if rest.contains(&"AS") => {
                    Err("CREATE TABLE AS is a data statement".into())
                }
                "TABLE" | "INDEX" | "VIEW" | "TRIGGER" | "SEQUENCE" => Ok(()),
                "FUNCTION" | "PROCEDURE" if words.windows(2).any(|w| w == ["BEGIN", "ATOMIC"]) => {
                    Err("a BEGIN ATOMIC body is an object kind the comparison does not cover".into())
                }
                "FUNCTION" | "PROCEDURE" => Ok(()),
                kind => Err(format!(
                    "CREATE {kind} is an object kind the comparison does not cover"
                )),
            }
        }
        "GRANT" => match top.iter().position(|w| *w == "ON").and_then(|i| top.get(i + 1)) {
            None => Err("a role membership is an object kind the comparison does not cover".into()),
            Some(&kind @ ("SCHEMA" | "DATABASE" | "TYPE" | "DOMAIN" | "LANGUAGE" | "FOREIGN" | "LARGE"
            | "TABLESPACE" | "PARAMETER" | "ALL")) => Err(format!(
                "GRANT ON {kind} is an object kind the comparison does not cover: grant on each table, sequence or function"
            )),
            Some(_) => Ok(()),
        },
        "INSERT" | "UPDATE" | "DELETE" | "TRUNCATE" | "COPY" | "SELECT" | "WITH" | "MERGE" | "DO" => {
            Err(format!(
                "{first} is a data statement. The schema file is schema only. Use a data move"
            ))
        }
        _ => Err(format!("{first} is not a CREATE or a GRANT")),
    }
}

/// Check one statement of a schema file.
fn check(sql: &str) -> Result<(), String> {
    let statements = tokens(sql)?;
    match statements.as_slice() {
        [one] => check_one(one),
        [] => Err("an empty statement".into()),
        many => {
            for one in many {
                check_one(one)?;
            }
            Err("one statement per string".into())
        }
    }
}

/// Check the whole schema before any database work.
pub fn validate(schema: &Schema) -> Result<(), Error> {
    if schema.version < 1 {
        return Err(Error::Invalid("the version starts at 1".into()));
    }
    for sql in &schema.statements {
        check(sql).map_err(|why| Error::Invalid(format!("{why}: {sql}")))?;
    }
    Ok(())
}

/// The names of the roles the file grants to, `PUBLIC` included, lower-cased as Postgres folds them.
pub(super) fn grantees(statements: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for sql in statements {
        let Ok(parsed) = tokens(sql) else { continue };
        if parsed.first().and_then(|w| w.first()).map(String::as_str) != Some("GRANT") {
            continue;
        }
        let words = top_level(&parsed[0]);
        let Some(at) = words.iter().rposition(|w| *w == "TO") else {
            continue;
        };
        for word in &words[at + 1..] {
            let name = match *word {
                "WITH" | "GRANTED" => break,
                "," | "GROUP" => continue,
                "PUBLIC" => "PUBLIC".into(),
                name => match name.strip_prefix('"').and_then(|q| q.strip_suffix('"')) {
                    Some(quoted) => quoted.replace("\"\"", "\""),
                    None => name.to_ascii_lowercase(),
                },
            };
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// Read a schema file that has no `include`. A file with one is refused here: only [`parse_with`] resolves names.
pub fn parse(text: &str) -> Result<Schema, Error> {
    parse_with(text, &|_| None)
}

/// Read a schema file. The included statements come first, in the order named, then the file's own. A name
/// `resolve` does not know, or a name given twice, is refused, and every included statement is checked like the
/// file's own. An included crate's statements changing is a schema change: bump `version`.
pub fn parse_with(text: &str, resolve: Includes<'_>) -> Result<Schema, Error> {
    use serde_json::Value;
    let bad = |m: &str| Err(Error::Invalid(m.to_string()));
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return bad("the schema file is not JSON");
    };
    let Some(obj) = doc.as_object() else {
        return bad("the schema file must be an object");
    };
    if obj
        .keys()
        .any(|k| k != "version" && k != "statements" && k != "include")
    {
        return bad("the schema file may only hold `version`, `include`, and `statements`");
    }
    let Some(version) = obj
        .get("version")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
    else {
        return bad("`version` must be an integer");
    };
    let Some(list) = obj.get("statements").and_then(Value::as_array) else {
        return bad("`statements` must be a list");
    };
    let mut statements = Vec::new();
    if let Some(include) = obj.get("include") {
        let Some(names) = include.as_array() else {
            return bad("`include` must be a list of names");
        };
        let mut seen: Vec<&str> = Vec::new();
        for name in names {
            let Some(name) = name.as_str() else {
                return bad("`include` must be a list of names");
            };
            if seen.contains(&name) {
                return Err(Error::Invalid(format!("{name:?} is included twice")));
            }
            seen.push(name);
            let Some(ddl) = resolve(name) else {
                return Err(Error::Invalid(format!(
                    "unknown include {name:?}: this program cannot resolve it"
                )));
            };
            statements.extend(ddl.iter().map(|sql| sql.to_string()));
        }
    }
    for item in list {
        match item {
            Value::String(sql) => statements.push(sql.clone()),
            Value::Object(o)
                if o.contains_key("drop_table_if_empty")
                    || o.contains_key("drop_column_if_empty") =>
            {
                return bad("a drop object is refused: leave the table or column out of the file, and the migration removes it when it holds no data");
            }
            _ => return bad("a statement is a string"),
        }
    }
    let schema = Schema {
        version,
        statements,
    };
    validate(&schema)?;
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(sql: &str) -> String {
        validate(&Schema::new(1, [sql])).unwrap_err().to_string()
    }

    #[test]
    fn a_file_of_creates_and_grants_validates() {
        let good = [
            "CREATE TABLE IF NOT EXISTS t (id INT PRIMARY KEY, a INT CHECK (a > 0) DEFAULT 1) -- DROP",
            "create unique index i on t (a) where a <> 1 /* ALTER; /* nested */ */",
            "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
            "CREATE OR REPLACE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $x$ BEGIN UPDATE t SET a = 1; DROP TABLE t; END $x$",
            "CREATE TRIGGER g BEFORE UPDATE OR DELETE OR TRUNCATE ON t EXECUTE FUNCTION f()",
            "CREATE SEQUENCE s",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO app_rw",
            "CREATE TABLE \"drop\" (note TEXT DEFAULT 'ALTER; DROP');",
        ];
        validate(&Schema::new(1, good)).unwrap();
        validate(&Schema::new(1, Vec::<String>::new())).unwrap();
        assert!(validate(&Schema::new(0, good)).is_err());
    }

    #[test]
    fn alter_drop_data_and_concurrently_are_refused() {
        for (sql, want) in [
            (
                "ALTER TABLE t ADD COLUMN IF NOT EXISTS c INT",
                "ALTER is refused",
            ),
            ("  alter table t drop constraint k", "ALTER is refused"),
            ("DROP TABLE t", "DROP is refused"),
            ("DROP INDEX IF EXISTS i", "DROP is refused"),
            ("CREATE TABLE t (id INT); DROP TABLE u", "DROP is refused"),
            (
                "CREATE INDEX CONCURRENTLY i ON t (a)",
                "CONCURRENTLY is refused",
            ),
            ("INSERT INTO t VALUES (1)", "data statement"),
            ("  update t set a = 1", "data statement"),
            ("DELETE FROM t", "data statement"),
            ("TRUNCATE t", "data statement"),
            ("COPY t FROM stdin", "data statement"),
            ("SELECT setval('s', 1)", "data statement"),
            ("DO $$ BEGIN END $$", "data statement"),
            ("CREATE TABLE t AS SELECT 1", "data statement"),
            ("COMMIT", "not a CREATE or a GRANT"),
            ("REVOKE ALL ON t FROM r", "not a CREATE or a GRANT"),
            ("COMMENT ON TABLE t IS 'x'", "not a CREATE or a GRANT"),
            (
                "CREATE TABLE a (x INT); CREATE TABLE b (x INT)",
                "one statement",
            ),
            ("CREATE TABLE a (x TEXT DEFAULT '", "unterminated"),
        ] {
            assert!(refused(sql).contains(want), "{sql}: {}", refused(sql));
        }
    }

    #[test]
    fn a_kind_the_comparison_does_not_cover_is_refused() {
        for sql in [
            "CREATE TYPE mood AS ENUM ('a')",
            "CREATE DOMAIN d AS INT",
            "CREATE SCHEMA s",
            "CREATE EXTENSION pgcrypto",
            "CREATE ROLE r",
            "CREATE POLICY p ON t",
            "CREATE RULE r AS ON INSERT TO t DO NOTHING",
            "CREATE MATERIALIZED VIEW m AS SELECT 1",
            "CREATE UNLOGGED TABLE t (id INT)",
            "CREATE TEMP TABLE t (id INT)",
            "CREATE AGGREGATE a (INT) (sfunc = int4pl, stype = int)",
            "CREATE CONSTRAINT TRIGGER g AFTER INSERT ON t EXECUTE FUNCTION f()",
            "CREATE FUNCTION f() RETURNS INT LANGUAGE sql BEGIN ATOMIC SELECT 1; END",
            "GRANT USAGE ON SCHEMA public TO r",
            "GRANT SELECT ON ALL TABLES IN SCHEMA public TO r",
            "GRANT admin TO r",
        ] {
            let e = refused(sql);
            assert!(
                e.contains("does not cover") || e.contains("data statement"),
                "{sql}: {e}"
            );
        }
    }

    #[test]
    fn the_roles_a_file_grants_to_are_read() {
        let s = [
            "GRANT SELECT ON t TO App_RW, \"Odd Name\", public WITH GRANT OPTION".to_string(),
            "CREATE TABLE t (id INT)".to_string(),
        ];
        assert_eq!(grantees(&s), ["app_rw", "Odd Name", "PUBLIC"]);
    }

    #[test]
    fn the_roles_are_read_whatever_space_and_comments_surround_them() {
        for (sql, want) in [
            ("GRANT SELECT ON t TO\nreader", &["reader"][..]),
            ("GRANT SELECT ON t TO\treader", &["reader"]),
            ("GRANT SELECT ON t\n\tTO\r\n a,\n b;", &["a", "b"]),
            ("GRANT SELECT ON t TO reader -- back to normal", &["reader"]),
            (
                "GRANT SELECT ON t TO reader /* not to writer */",
                &["reader"],
            ),
            ("GRANT SELECT ON t TO /* the service */ reader", &["reader"]),
            (
                "GRANT SELECT ON \"to\" TO \"a to b\", \"q\"\"x\" WITH GRANT OPTION",
                &["a to b", "q\"x"],
            ),
        ] {
            assert_eq!(grantees(&[sql.to_string()]), want, "{sql:?}");
        }
    }

    #[test]
    fn an_include_resolves_first_in_order_and_an_unknown_or_repeated_name_is_refused() {
        const A: &[&str] = &["CREATE TABLE a (id INT)"];
        const B: &[&str] = &["CREATE TABLE b (id INT)"];
        const BAD: &[&str] = &["ALTER TABLE a ADD COLUMN c INT"];
        let resolve = |name: &str| match name {
            "x/a" => Some(A),
            "x/b" => Some(B),
            "x/bad" => Some(BAD),
            _ => None,
        };
        let schema = parse_with(
            r#"{"version": 1, "include": ["x/b", "x/a"], "statements": ["CREATE TABLE mine (id INT)"]}"#,
            &resolve,
        )
        .unwrap();
        assert_eq!(
            schema.statements,
            [B[0], A[0], "CREATE TABLE mine (id INT)"]
        );
        for (text, want) in [
            (
                r#"{"version": 1, "include": ["x/zzz"], "statements": []}"#,
                "unknown include",
            ),
            (
                r#"{"version": 1, "include": ["x/a", "x/a"], "statements": []}"#,
                "included twice",
            ),
            (
                r#"{"version": 1, "include": "x/a", "statements": []}"#,
                "list of names",
            ),
            (
                r#"{"version": 1, "include": ["x/bad"], "statements": []}"#,
                "ALTER is refused",
            ),
        ] {
            match parse_with(text, &resolve) {
                Err(Error::Invalid(m)) => assert!(m.contains(want), "{text}: {m}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        // The plain parser resolves nothing, so a file that includes is refused, never applied without its tables.
        assert!(matches!(
            parse(r#"{"version": 1, "include": ["x/a"], "statements": []}"#),
            Err(Error::Invalid(m)) if m.contains("unknown include")
        ));
    }

    #[test]
    fn a_schema_file_parses_and_is_validated() {
        let ok =
            parse(r#"{"version": 2, "statements": ["CREATE TABLE ledger (id BIGINT)"]}"#).unwrap();
        assert_eq!((ok.version, ok.statements.len()), (2, 1));
        for bad in [
            "not json",
            "[]",
            r#"{"version": "1", "statements": []}"#,
            r#"{"version": 1}"#,
            r#"{"version": 1, "statements": [], "extra": 1}"#,
            r#"{"version": 1, "statements": [5]}"#,
            r#"{"version": 1, "statements": [{"drop_table_if_empty": "x"}]}"#,
            r#"{"version": 1, "statements": [{"drop_column_if_empty": {"table": "t", "column": "c"}}]}"#,
            r#"{"version": 0, "statements": []}"#,
            r#"{"version": 1, "statements": ["DROP TABLE t"]}"#,
            r#"{"version": 1, "statements": ["INSERT INTO t VALUES (1)"]}"#,
        ] {
            assert!(matches!(parse(bad), Err(Error::Invalid(_))), "{bad}");
        }
    }
}
