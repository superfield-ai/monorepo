//! What one schema holds, read from the Postgres catalog. Every definition is deparsed by Postgres with that
//! schema on the search path, so two schemas that hold the same object give the same text.
//!
//! Only objects the connected role owns, and no extension's, are read.

use std::collections::{BTreeMap, BTreeSet};

use melt_pg::{Connection, PgError};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub collation: String,
    pub not_null: bool,
    pub default: String,
    /// `a` always, `d` by default, or empty.
    pub identity: String,
    /// `s` stored, or empty.
    pub generated: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constraint {
    /// `p` primary key, `u` unique, `f` foreign key, `c` check, `x` exclusion.
    pub kind: String,
    pub definition: String,
    /// The referenced table of a foreign key, else empty.
    pub references: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sequence {
    pub data_type: String,
    /// `INCREMENT BY`, `MINVALUE`, `MAXVALUE`, `START WITH`, `CACHE`, `CYCLE`, as one clause.
    pub options: String,
    /// The column that owns it, as `serial` makes it: table and column.
    pub owned_by: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub definition: String,
    /// `security_invoker=true` and the like.
    pub options: String,
    /// The views this one reads.
    pub reads: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Grant {
    /// `TABLE`, `SEQUENCE` or `FUNCTION`.
    pub kind: String,
    /// The name, or `name(input argument types)` of a function.
    pub object: String,
    /// The column of a column grant, else empty.
    pub column: String,
    pub role: String,
    pub privilege: String,
    pub grantable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Catalog {
    /// Ordinary tables and their columns, in catalog order.
    pub tables: BTreeMap<String, Vec<Column>>,
    /// Keyed by table and name.
    pub constraints: BTreeMap<(String, String), Constraint>,
    /// Indexes that back no constraint, keyed by table and name.
    pub indexes: BTreeMap<(String, String), String>,
    /// Keyed by table and name.
    pub triggers: BTreeMap<(String, String), String>,
    /// Keyed by `name(input argument types)`, which is what Postgres identifies a routine by: a parameter name
    /// is not part of it. The definition names no schema.
    pub functions: BTreeMap<String, String>,
    pub views: BTreeMap<String, View>,
    /// Sequences that back no identity column.
    pub sequences: BTreeMap<String, Sequence>,
    pub grants: BTreeSet<Grant>,
    /// Things of a kind the comparison does not cover, one line each.
    pub others: BTreeSet<String>,
}

impl Catalog {
    /// What a wanted schema may not hold.
    pub fn uncovered(&self) -> Vec<String> {
        self.others.iter().cloned().collect()
    }
}

/// The relations of the schema `$1` that the connected role owns and no extension does.
const MINE: &str = "c.relnamespace = $1::text::regnamespace AND c.relowner = current_user::regrole
     AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = 'pg_class'::regclass AND e.objid = c.oid AND e.deptype = 'e')";
const MY_FUNCTIONS: &str = "p.pronamespace = $1::text::regnamespace AND p.proowner = current_user::regrole
     AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = 'pg_proc'::regclass AND e.objid = p.oid AND e.deptype = 'e')";

type Row = Vec<String>;

fn rows(c: &mut Connection, sql: &str, schema: &str) -> Result<Vec<Row>, PgError> {
    Ok(c.query(sql, &[Some(schema)])?
        .rows
        .into_iter()
        .map(|r| r.into_iter().map(Option::unwrap_or_default).collect())
        .collect())
}

/// Read the schema `schema`. It must be first on the connection's search path, so names in it are not qualified.
pub fn read(c: &mut Connection, schema: &str) -> Result<Catalog, PgError> {
    let mut out = Catalog::default();

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, c.relkind::text, c.relpersistence::text, c.relrowsecurity::text,
                    coalesce(array_to_string(c.reloptions, ','), ''),
                    (SELECT count(*) FROM pg_inherits i WHERE i.inhrelid = c.oid OR i.inhparent = c.oid)::text
             FROM pg_class c WHERE {MINE} AND c.relkind IN ('r', 'p', 'm', 'f') ORDER BY 1"
        ),
        schema,
    )? {
        let [name, kind, persistence, row_security, options, inherits] = &r[..] else {
            continue;
        };
        for (is, what) in [
            (kind == "p", "a partitioned table"),
            (kind == "m", "a materialized view"),
            (kind == "f", "a foreign table"),
            (persistence != "p", "an unlogged table"),
            (row_security == "true", "row level security"),
            (!options.is_empty(), "storage parameters"),
            (inherits != "0", "table inheritance"),
        ] {
            if is {
                out.others.insert(format!("{what} ({name})"));
            }
        }
        if kind == "r" {
            out.tables.insert(name.clone(), Vec::new());
        }
    }

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod),
                    coalesce((SELECT co.collname::text FROM pg_collation co, pg_type t
                              WHERE t.oid = a.atttypid AND co.oid = a.attcollation AND a.attcollation <> t.typcollation), ''),
                    a.attnotnull::text, coalesce(pg_get_expr(d.adbin, d.adrelid), ''),
                    a.attidentity::text, a.attgenerated::text
             FROM pg_class c
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
             LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
             WHERE {MINE} AND c.relkind = 'r' ORDER BY c.relname, a.attnum"
        ),
        schema,
    )? {
        let [table, name, data_type, collation, not_null, default, identity, generated] = &r[..]
        else {
            continue;
        };
        if let Some(columns) = out.tables.get_mut(table) {
            columns.push(Column {
                name: name.clone(),
                data_type: data_type.clone(),
                collation: collation.clone(),
                not_null: not_null == "true",
                default: default.clone(),
                identity: identity.trim_matches('\0').to_string(),
                generated: generated.trim_matches('\0').to_string(),
            });
        }
    }

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, k.conname::text, k.contype::text, pg_get_constraintdef(k.oid),
                    coalesce(f.relname::text, '')
             FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
             LEFT JOIN pg_class f ON f.oid = k.confrelid
             WHERE {MINE} AND c.relkind = 'r' AND k.contype IN ('p', 'u', 'f', 'c', 'x')"
        ),
        schema,
    )? {
        let [table, name, kind, definition, references] = &r[..] else {
            continue;
        };
        out.constraints.insert(
            (table.clone(), name.clone()),
            Constraint {
                kind: kind.clone(),
                definition: definition.clone(),
                references: references.clone(),
            },
        );
    }

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, i.relname::text, pg_get_indexdef(x.indexrelid, 0, true)
             FROM pg_index x JOIN pg_class c ON c.oid = x.indrelid JOIN pg_class i ON i.oid = x.indexrelid
             WHERE {MINE} AND c.relkind = 'r'
               AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = x.indexrelid AND k.contype IN ('p', 'u', 'x'))"
        ),
        schema,
    )? {
        out.indexes
            .insert((r[0].clone(), r[1].clone()), r[2].clone());
    }

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, t.tgname::text, pg_get_triggerdef(t.oid, true)
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
             WHERE {MINE} AND NOT t.tgisinternal"
        ),
        schema,
    )? {
        out.triggers
            .insert((r[0].clone(), r[1].clone()), r[2].clone());
    }

    for r in rows(
        c,
        &format!(
            "SELECT quote_ident(p.proname), oidvectortypes(p.proargtypes), p.prokind::text,
                    CASE WHEN p.prokind IN ('f', 'p') THEN pg_get_functiondef(p.oid) ELSE '' END
             FROM pg_proc p WHERE {MY_FUNCTIONS}"
        ),
        schema,
    )? {
        let signature = format!("{}({})", r[0], r[1]);
        if r[2] != "f" && r[2] != "p" {
            out.others
                .insert(format!("an aggregate or window function ({signature})"));
            continue;
        }
        // The header of `pg_get_functiondef` always names the schema. Take it out.
        let mut definition = r[3].clone();
        for kind in ["FUNCTION ", "PROCEDURE "] {
            for prefix in [schema.to_string(), quote(schema)] {
                definition = definition.replacen(&format!("{kind}{prefix}."), kind, 1);
            }
        }
        out.functions.insert(signature, definition);
    }

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, pg_get_viewdef(c.oid, true), coalesce(array_to_string(c.reloptions, ','), '')
             FROM pg_class c WHERE {MINE} AND c.relkind = 'v'"
        ),
        schema,
    )? {
        out.views.insert(
            r[0].clone(),
            View {
                definition: r[1].clone(),
                options: r[2].clone(),
                reads: BTreeSet::new(),
            },
        );
    }
    for r in rows(
        c,
        &format!(
            "SELECT DISTINCT c.relname::text, r.relname::text
             FROM pg_class c
             JOIN pg_rewrite w ON w.ev_class = c.oid
             JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass AND d.objid = w.oid AND d.refclassid = 'pg_class'::regclass
             JOIN pg_class r ON r.oid = d.refobjid AND r.relkind = 'v' AND r.oid <> c.oid
             WHERE {MINE} AND c.relkind = 'v'"
        ),
        schema,
    )? {
        if let Some(view) = out.views.get_mut(&r[0]) {
            view.reads.insert(r[1].clone());
        }
    }

    for r in rows(
        c,
        &format!(
            "SELECT c.relname::text, format_type(s.seqtypid, NULL), s.seqincrement::text, s.seqmin::text,
                    s.seqmax::text, s.seqstart::text, s.seqcache::text, s.seqcycle::text,
                    coalesce(t.relname::text, ''), coalesce(a.attname::text, '')
             FROM pg_class c JOIN pg_sequence s ON s.seqrelid = c.oid
             LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = c.oid
                  AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
             LEFT JOIN pg_class t ON t.oid = d.refobjid
             LEFT JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
             WHERE {MINE} AND d.deptype IS DISTINCT FROM 'i'"
        ),
        schema,
    )? {
        out.sequences.insert(
            r[0].clone(),
            Sequence {
                data_type: r[1].clone(),
                options: format!(
                    "INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {} {}",
                    r[2],
                    r[3],
                    r[4],
                    r[5],
                    r[6],
                    if r[7] == "true" { "CYCLE" } else { "NO CYCLE" }
                ),
                owned_by: (!r[8].is_empty()).then(|| (r[8].clone(), r[9].clone())),
            },
        );
    }

    for r in rows(
        c,
        "SELECT 'a type (' || t.typname || ')' FROM pg_type t
         WHERE t.typnamespace = $1::text::regnamespace AND t.typowner = current_user::regrole
           AND (t.typtype IN ('e', 'd', 'r') OR t.typtype = 'c' AND (SELECT relkind FROM pg_class WHERE oid = t.typrelid) = 'c')
           AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = 'pg_type'::regclass AND e.objid = t.oid AND e.deptype = 'e')
         UNION ALL
         SELECT 'a row security policy (' || p.polname || ')' FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid
         WHERE c.relnamespace = $1::text::regnamespace
         UNION ALL
         SELECT 'a rule (' || w.rulename || ')' FROM pg_rewrite w JOIN pg_class c ON c.oid = w.ev_class
         WHERE c.relnamespace = $1::text::regnamespace AND w.rulename <> '_RETURN'",
        schema,
    )? {
        out.others.insert(r[0].clone());
    }

    for r in rows(
        c,
        &format!(
            "SELECT CASE c.relkind WHEN 'S' THEN 'SEQUENCE' ELSE 'TABLE' END, c.relname::text, '',
                    coalesce(g.rolname::text, 'PUBLIC'), a.privilege_type, a.is_grantable::text
             FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a LEFT JOIN pg_roles g ON g.oid = a.grantee
             WHERE {MINE} AND c.relkind IN ('r', 'v', 'S') AND a.grantee <> c.relowner
             UNION ALL
             SELECT 'TABLE', c.relname::text, t.attname::text,
                    coalesce(g.rolname::text, 'PUBLIC'), a.privilege_type, a.is_grantable::text
             FROM pg_class c JOIN pg_attribute t ON t.attrelid = c.oid AND NOT t.attisdropped
             CROSS JOIN LATERAL aclexplode(t.attacl) a LEFT JOIN pg_roles g ON g.oid = a.grantee
             WHERE {MINE} AND c.relkind IN ('r', 'v') AND a.grantee <> c.relowner"
        ),
        schema,
    )?
    .into_iter()
    .chain(rows(
        c,
        &format!(
            "SELECT 'FUNCTION', quote_ident(p.proname) || '(' || oidvectortypes(p.proargtypes) || ')', '',
                    coalesce(g.rolname::text, 'PUBLIC'), a.privilege_type, a.is_grantable::text
             FROM pg_proc p CROSS JOIN LATERAL aclexplode(coalesce(p.proacl, acldefault('f', p.proowner))) a
             LEFT JOIN pg_roles g ON g.oid = a.grantee
             WHERE {MY_FUNCTIONS} AND a.grantee <> p.proowner"
        ),
        schema,
    )?) {
        out.grants.insert(Grant {
            kind: r[0].clone(),
            object: r[1].clone(),
            column: r[2].clone(),
            role: r[3].clone(),
            privilege: r[4].clone(),
            grantable: r[5] == "true",
        });
    }

    Ok(out)
}

/// An identifier as Postgres writes it: bare when it can be, quoted otherwise.
pub fn quote(name: &str) -> String {
    let bare = !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if bare {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}
