//! The difference between the wanted catalog and the live one, and the statements that close it.
//!
//! Statements run in phases: what the file no longer names goes first, then what is missing is created, then
//! what holds no data is removed, then grants. A step that must be atomic (a changed constraint, index or
//! trigger) is one unit under a savepoint, so a rule the rows do not meet leaves the old object in place.

use std::collections::{BTreeMap, BTreeSet};

use melt_pg::{Connection, PgError};

use super::catalog::{self, Catalog, Column, Grant};
use super::{Error, Report};

/// An identifier, always quoted.
pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The roles whose grants the file owns: the ones it grants to now, and the ones it granted to before.
pub fn managed_roles(
    c: &mut Connection,
    live: &Catalog,
    now: Vec<String>,
) -> Result<BTreeSet<String>, PgError> {
    let mut out: BTreeSet<String> = now.into_iter().collect();
    if live.tables.contains_key("schema_grantees") {
        for row in c.query("SELECT role FROM schema_grantees", &[])?.rows {
            out.extend(row.into_iter().flatten());
        }
    }
    Ok(out)
}

/// Statements that succeed or fail together.
#[derive(Debug, Clone)]
struct Unit {
    sql: Vec<String>,
    /// What the unit makes, for the report when it is left.
    what: String,
    /// What to run when Postgres cannot replace the object in place.
    fallback: Vec<String>,
}

impl Unit {
    fn new(what: impl Into<String>, sql: Vec<String>) -> Self {
        Unit {
            sql,
            what: what.into(),
            fallback: Vec::new(),
        }
    }
}

/// The SQLSTATE says the rows do not meet the rule.
fn is_data(code: &str) -> bool {
    code.starts_with("23") || code.starts_with("22")
}

/// The SQLSTATE says another unit of the same phase may have to run first.
fn is_order(code: &str) -> bool {
    matches!(code, "42P01" | "42883" | "42704" | "42703" | "2BP01")
}

/// The SQLSTATE can follow from a column whose type was left as it is.
fn is_type(code: &str) -> bool {
    matches!(
        code,
        "42804" | "42883" | "42846" | "42P16" | "42P17" | "0A000"
    )
}

pub struct Run<'a> {
    pub c: &'a mut Connection,
    pub target: &'a str,
    pub wanted: &'a Catalog,
    pub managed: &'a BTreeSet<String>,
    /// False to list the statements without running one against the live schema.
    pub execute: bool,
    pub report: &'a mut Report,
}

impl Run<'_> {
    /// Run the units, repeating the ones that wait on another until a pass makes no progress.
    fn phase(&mut self, mut units: Vec<Unit>, mismatched: bool) -> Result<(), Error> {
        if !self.execute {
            for u in units {
                self.report.statements.extend(u.sql);
            }
            return Ok(());
        }
        loop {
            let before = units.len();
            let mut waiting: Vec<(Unit, PgError)> = Vec::new();
            for mut unit in units {
                while let Some(e) = self.attempt(&unit.sql)? {
                    let code = e.sqlstate().unwrap_or("").to_string();
                    if matches!(code.as_str(), "42P13" | "42P16") && !unit.fallback.is_empty() {
                        unit.sql = std::mem::take(&mut unit.fallback);
                        continue;
                    }
                    if is_data(&code) {
                        self.report.left.push(format!(
                            "{}: the rows do not meet it (SQLSTATE {code})",
                            unit.what
                        ));
                    } else if is_order(&code) || mismatched && is_type(&code) {
                        waiting.push((unit, e));
                    } else if matches!(code.as_str(), "40001" | "40P01") {
                        return Err(Error::Pg(e));
                    } else {
                        return Err(Error::Failed(format!(
                            "{e} in the statement: {}",
                            unit.sql.join("; ")
                        )));
                    }
                    break;
                }
            }
            if waiting.is_empty() {
                return Ok(());
            }
            if waiting.len() == before {
                for (unit, e) in waiting {
                    let code = e.sqlstate().unwrap_or("");
                    if code == "2BP01" {
                        self.report.left.push(format!(
                            "{}: something the migration keeps depends on it",
                            unit.what
                        ));
                    } else if mismatched && is_type(code) {
                        self.report.left.push(format!(
                            "{}: it does not fit a column whose type was left (SQLSTATE {code})",
                            unit.what
                        ));
                    } else {
                        return Err(Error::Failed(format!(
                            "{e} in the statement: {}",
                            unit.sql.join("; ")
                        )));
                    }
                }
                return Ok(());
            }
            units = waiting.into_iter().map(|(u, _)| u).collect();
        }
    }

    /// Run one unit under a savepoint. `Some` is the error that rolled it back.
    fn attempt(&mut self, sql: &[String]) -> Result<Option<PgError>, Error> {
        self.c.batch_execute("SAVEPOINT melt_unit")?;
        for statement in sql {
            if let Err(e) = self.c.batch_execute(statement) {
                self.c.batch_execute("ROLLBACK TO SAVEPOINT melt_unit")?;
                return Ok(Some(e));
            }
        }
        self.c.batch_execute("RELEASE SAVEPOINT melt_unit")?;
        self.report.statements.extend(sql.iter().cloned());
        Ok(None)
    }

    fn exists(&mut self, sql: &str) -> Result<bool, PgError> {
        Ok(self
            .c
            .query(&format!("SELECT (EXISTS ({sql}))::text"), &[])?
            .rows[0][0]
            .as_deref()
            == Some("true"))
    }

    /// True when `sql` finds no row. A table found empty is locked and asked again, so no row arrives between
    /// the question and the drop.
    fn holds_nothing(&mut self, table: &str, sql: &str) -> Result<bool, PgError> {
        if self.exists(sql)? {
            return Ok(false);
        }
        if !self.execute {
            return Ok(true);
        }
        self.c.batch_execute(&format!(
            "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
            ident(table)
        ))?;
        Ok(!self.exists(sql)?)
    }

    pub fn converge(&mut self, live: &Catalog) -> Result<(), Error> {
        let wanted = self.wanted;
        // Columns that are in both and cannot be changed in place.
        let mut mismatched: BTreeSet<(String, String)> = BTreeSet::new();
        for (table, columns) in &wanted.tables {
            let Some(have) = live.tables.get(table) else {
                continue;
            };
            for w in columns {
                let Some(l) = have.iter().find(|l| l.name == w.name) else {
                    continue;
                };
                if let Some(why) = cannot_change(w, l) {
                    mismatched.insert((table.clone(), w.name.clone()));
                    self.report
                        .left
                        .push(format!("column {table}.{}: {why}: left as it is", w.name));
                }
            }
        }
        let odd = !mismatched.is_empty();
        // A table of the file, as the live schema holds it.
        let named = |t: &str| wanted.tables.contains_key(t) || wanted.views.contains_key(t);

        // 1. Views the file does not name.
        let units = live
            .views
            .keys()
            .filter(|v| !wanted.views.contains_key(*v))
            .map(|v| Unit::new(format!("view {v}"), vec![format!("DROP VIEW {}", ident(v))]))
            .collect();
        self.phase(units, odd)?;

        // 2. Triggers the file does not name.
        let units = live
            .triggers
            .keys()
            .filter(|k| named(&k.0) && !wanted.triggers.contains_key(*k))
            .map(|(t, n)| {
                Unit::new(
                    format!("trigger {n} on {t}"),
                    vec![format!("DROP TRIGGER {} ON {}", ident(n), ident(t))],
                )
            })
            .collect();
        self.phase(units, odd)?;

        // 3. Constraints and indexes the file does not name, foreign keys first.
        let drop_constraint =
            |t: &str, n: &str| format!("ALTER TABLE {} DROP CONSTRAINT {}", ident(t), ident(n));
        let unnamed: Vec<_> = live
            .constraints
            .iter()
            .filter(|(k, _)| named(&k.0) && !wanted.constraints.contains_key(*k))
            .collect();
        // Foreign keys that go with a key that is removed or changed, to be added again.
        let mut gone: BTreeSet<(String, String)> = BTreeSet::new();
        let referencing = |table: &str| -> Vec<(String, String)> {
            live.constraints
                .iter()
                .filter(|(k, v)| v.kind == "f" && v.references == table && named(&k.0))
                .map(|(k, _)| k.clone())
                .collect()
        };
        for foreign in [true, false] {
            let mut units = Vec::new();
            for ((t, n), constraint) in &unnamed {
                if (constraint.kind == "f") != foreign {
                    continue;
                }
                let mut sql = Vec::new();
                if constraint.kind == "p" || constraint.kind == "u" {
                    for (ft, fname) in referencing(t) {
                        if wanted
                            .constraints
                            .contains_key(&(ft.clone(), fname.clone()))
                            && gone.insert((ft.clone(), fname.clone()))
                        {
                            sql.push(drop_constraint(&ft, &fname));
                        }
                    }
                }
                sql.push(drop_constraint(t, n));
                units.push(Unit::new(format!("constraint {n} on {t}"), sql));
            }
            self.phase(units, odd)?;
        }
        let units = live
            .indexes
            .keys()
            .filter(|k| named(&k.0) && !wanted.indexes.contains_key(*k))
            .map(|(t, n)| {
                Unit::new(
                    format!("index {n} on {t}"),
                    vec![format!("DROP INDEX {}", ident(n))],
                )
            })
            .collect();
        self.phase(units, odd)?;

        // 4. Sequences, functions and tables that are missing.
        let units = wanted
            .sequences
            .iter()
            .filter(|(n, _)| !live.sequences.contains_key(*n))
            .filter(|(n, _)| !identity_name_taken(live, n))
            .map(|(n, s)| {
                Unit::new(
                    format!("sequence {n}"),
                    vec![format!(
                        "CREATE SEQUENCE {} AS {} {}",
                        ident(n),
                        s.data_type,
                        s.options
                    )],
                )
            })
            .collect();
        self.phase(units, odd)?;

        // A body may read a table that does not exist yet.
        self.c
            .batch_execute("SET LOCAL check_function_bodies = off")?;
        let units = wanted
            .functions
            .iter()
            .filter(|(k, def)| live.functions.get(*k) != Some(*def))
            .map(|(k, def)| {
                let mut unit = Unit::new(format!("function {k}"), vec![def.clone()]);
                unit.fallback = vec![format!("DROP ROUTINE {k}"), def.clone()];
                unit
            })
            .collect::<Vec<_>>();
        // A function whose argument or result is a row of a new table waits for the tables.
        let (late, early): (Vec<Unit>, Vec<Unit>) = units.into_iter().partition(|u| {
            // Everything before the body: the arguments and the result type.
            let header = u.sql[0].split("\n LANGUAGE ").next().unwrap_or("");
            wanted.tables.keys().any(|t| {
                !live.tables.contains_key(t)
                    && header
                        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .any(|word| word == t)
            })
        });
        self.phase(early, odd)?;

        let units = wanted
            .tables
            .iter()
            .filter(|(t, _)| !live.tables.contains_key(*t))
            .map(|(t, columns)| {
                let columns: Vec<String> = columns.iter().map(|c| clause(c, true)).collect();
                Unit::new(
                    format!("table {t}"),
                    vec![format!(
                        "CREATE TABLE {} ({})",
                        ident(t),
                        columns.join(", ")
                    )],
                )
            })
            .collect();
        self.phase(units, odd)?;
        self.phase(late, odd)?;

        // 5. Columns: add the missing ones, then defaults and NOT NULL.
        let mut adds = Vec::new();
        let mut alters = Vec::new();
        for (table, columns) in &wanted.tables {
            let Some(have) = live.tables.get(table) else {
                continue;
            };
            let t = ident(table);
            for w in columns {
                let col = ident(&w.name);
                let set_not_null = || {
                    Unit::new(
                        format!("NOT NULL on {table}.{}", w.name),
                        vec![format!("ALTER TABLE {t} ALTER COLUMN {col} SET NOT NULL")],
                    )
                };
                let Some(l) = have.iter().find(|l| l.name == w.name) else {
                    adds.push(Unit::new(
                        format!("column {table}.{}", w.name),
                        vec![format!("ALTER TABLE {t} ADD COLUMN {}", clause(w, false))],
                    ));
                    // An identity column is NOT NULL by itself.
                    if w.not_null && w.identity.is_empty() {
                        alters.push(set_not_null());
                    }
                    continue;
                };
                if mismatched.contains(&(table.clone(), w.name.clone())) {
                    continue;
                }
                if w.generated.is_empty() && w.default != l.default {
                    let change = if w.default.is_empty() {
                        "DROP DEFAULT".to_string()
                    } else {
                        format!("SET DEFAULT {}", w.default)
                    };
                    alters.push(Unit::new(
                        format!("default of {table}.{}", w.name),
                        vec![format!("ALTER TABLE {t} ALTER COLUMN {col} {change}")],
                    ));
                }
                match (w.not_null, l.not_null) {
                    (true, false) => {
                        // Without a run there is no error to read, so ask the rows.
                        if !self.execute
                            && self.exists(&format!("SELECT 1 FROM {t} WHERE {col} IS NULL"))?
                        {
                            self.report.left.push(format!(
                                "NOT NULL on {table}.{}: the rows do not meet it",
                                w.name
                            ));
                        } else {
                            alters.push(set_not_null());
                        }
                    }
                    (false, true) => alters.push(Unit::new(
                        format!("nullability of {table}.{}", w.name),
                        vec![format!("ALTER TABLE {t} ALTER COLUMN {col} DROP NOT NULL")],
                    )),
                    _ => {}
                }
            }
        }
        self.phase(adds, odd)?;
        self.phase(alters, odd)?;

        let units = wanted
            .sequences
            .iter()
            .filter_map(|(n, w)| {
                let l = live.sequences.get(n);
                let mut sql = Vec::new();
                if let Some(l) = l {
                    if l.data_type != w.data_type || l.options != w.options {
                        sql.push(format!(
                            "ALTER SEQUENCE {} AS {} {}",
                            ident(n),
                            w.data_type,
                            w.options
                        ));
                    }
                }
                if l.and_then(|l| l.owned_by.as_ref()) != w.owned_by.as_ref() {
                    let owner = match &w.owned_by {
                        Some((t, c)) => format!("{}.{}", ident(t), ident(c)),
                        None => "NONE".into(),
                    };
                    sql.push(format!("ALTER SEQUENCE {} OWNED BY {owner}", ident(n)));
                }
                (!sql.is_empty()).then(|| Unit::new(format!("sequence {n}"), sql))
            })
            .collect();
        self.phase(units, odd)?;

        // 6. Keys and checks, then indexes, then foreign keys.
        let add_constraint = |t: &str, n: &str, definition: &str| {
            format!(
                "ALTER TABLE {} ADD CONSTRAINT {} {definition}",
                ident(t),
                ident(n)
            )
        };
        let mut keys = Vec::new();
        for ((t, n), w) in wanted.constraints.iter().filter(|(_, w)| w.kind != "f") {
            let key = (t.clone(), n.clone());
            let what = format!("constraint {n} on {t}");
            match live.constraints.get(&key) {
                Some(l) if l == w => {}
                Some(l) => {
                    let mut sql = Vec::new();
                    let mut again = Vec::new();
                    if l.kind == "p" || l.kind == "u" {
                        for (ft, fname) in referencing(t) {
                            let fkey = (ft.clone(), fname.clone());
                            if let Some(f) = wanted.constraints.get(&fkey) {
                                sql.push(drop_constraint(&ft, &fname));
                                again.push(add_constraint(&ft, &fname, &f.definition));
                            }
                        }
                    }
                    sql.push(drop_constraint(t, n));
                    sql.push(add_constraint(t, n, &w.definition));
                    sql.extend(again);
                    keys.push(Unit::new(what, sql));
                }
                None => keys.push(Unit::new(what, vec![add_constraint(t, n, &w.definition)])),
            }
        }
        self.phase(keys, odd)?;

        let units = wanted
            .indexes
            .iter()
            .filter(|(k, w)| live.indexes.get(*k) != Some(*w))
            .map(|(k, w)| {
                let mut sql = Vec::new();
                if live.indexes.contains_key(k) {
                    sql.push(format!("DROP INDEX {}", ident(&k.1)));
                }
                sql.push(w.clone());
                Unit::new(format!("index {} on {}", k.1, k.0), sql)
            })
            .collect();
        self.phase(units, odd)?;

        let units = wanted
            .constraints
            .iter()
            .filter(|(k, w)| {
                w.kind == "f" && (gone.contains(*k) || live.constraints.get(*k) != Some(*w))
            })
            .map(|(k, w)| {
                let (t, n) = k;
                let mut sql = Vec::new();
                if live.constraints.contains_key(k) && !gone.contains(k) {
                    sql.push(drop_constraint(t, n));
                }
                sql.push(add_constraint(t, n, &w.definition));
                Unit::new(format!("constraint {n} on {t}"), sql)
            })
            .collect();
        self.phase(units, odd)?;

        // 7. Views, then triggers.
        let create_view = |name: &str| {
            let v = &wanted.views[name];
            let with = if v.options.is_empty() {
                String::new()
            } else {
                format!(" WITH ({})", v.options)
            };
            format!(
                "CREATE OR REPLACE VIEW {}{with} AS {}",
                ident(name),
                v.definition.trim_end_matches(';')
            )
        };
        let mut recreated: BTreeSet<String> = BTreeSet::new();
        let mut units = Vec::new();
        for (name, w) in &wanted.views {
            let same = live
                .views
                .get(name)
                .is_some_and(|l| l.definition == w.definition && l.options == w.options);
            if same {
                continue;
            }
            let mut unit = Unit::new(format!("view {name}"), vec![create_view(name)]);
            if live.views.contains_key(name) {
                let dependents = dependents(live, name);
                recreated.extend(dependents.iter().cloned());
                recreated.insert(name.clone());
                for d in dependents.iter().rev() {
                    unit.fallback.push(format!("DROP VIEW {}", ident(d)));
                }
                unit.fallback.push(format!("DROP VIEW {}", ident(name)));
                unit.fallback.push(create_view(name));
                for d in &dependents {
                    if wanted.views.contains_key(d) {
                        unit.fallback.push(create_view(d));
                    }
                }
            }
            units.push(unit);
        }
        self.phase(units, odd)?;

        let units = wanted
            .triggers
            .iter()
            // A view that was dropped and created again lost its triggers.
            .filter(|(k, w)| live.triggers.get(*k) != Some(*w) || recreated.contains(&k.0))
            .map(|(k, w)| {
                let (t, n) = k;
                let replace = live.triggers.contains_key(k);
                let mut sql = vec![if replace {
                    w.replacen("CREATE TRIGGER", "CREATE OR REPLACE TRIGGER", 1)
                } else {
                    w.clone()
                }];
                if recreated.contains(t) {
                    sql = vec![w.replacen("CREATE TRIGGER", "CREATE OR REPLACE TRIGGER", 1)];
                }
                Unit::new(format!("trigger {n} on {t}"), sql)
            })
            .collect();
        self.phase(units, odd)?;

        // 8. Functions the file does not name.
        let units = live
            .functions
            .keys()
            .filter(|k| !wanted.functions.contains_key(*k))
            .map(|k| Unit::new(format!("function {k}"), vec![format!("DROP ROUTINE {k}")]))
            .collect();
        self.phase(units, odd)?;

        self.remove_empty(live)?;
        self.grants(live)
    }

    /// Tables and columns the file does not name go when they hold no data.
    fn remove_empty(&mut self, live: &Catalog) -> Result<(), Error> {
        let wanted = self.wanted;
        let mut units = Vec::new();
        for (table, columns) in &live.tables {
            let t = ident(table);
            let Some(keep) = wanted.tables.get(table) else {
                if self.holds_nothing(table, &format!("SELECT 1 FROM {t}"))? {
                    units.push(Unit::new(
                        format!("table {table}"),
                        vec![format!("DROP TABLE {t}")],
                    ));
                } else {
                    self.report.left.push(format!(
                        "table {table}: not in the file and holds data: left in place"
                    ));
                }
                continue;
            };
            for column in columns {
                if keep.iter().any(|w| w.name == column.name) {
                    continue;
                }
                let col = ident(&column.name);
                if self
                    .holds_nothing(table, &format!("SELECT 1 FROM {t} WHERE {col} IS NOT NULL"))?
                {
                    units.push(Unit::new(
                        format!("column {table}.{}", column.name),
                        vec![format!("ALTER TABLE {t} DROP COLUMN {col}")],
                    ));
                } else {
                    let strict = if column.not_null {
                        ", and it is still NOT NULL"
                    } else {
                        ""
                    };
                    self.report.left.push(format!(
                        "column {table}.{}: not in the file and holds data: left in place{strict}",
                        column.name
                    ));
                }
            }
        }
        for (name, sequence) in &live.sequences {
            if !wanted.sequences.contains_key(name) && sequence.owned_by.is_none() {
                self.report.left.push(format!(
                    "sequence {name}: not in the file, and its value is state: left in place"
                ));
            }
        }
        self.phase(units, false)
    }

    /// What the database's default privileges give each role on a new object of the live schema.
    fn default_privileges(&mut self) -> Result<BTreeSet<(String, String, String)>, PgError> {
        let rows = self.c.query(
            "SELECT CASE d.defaclobjtype WHEN 'r' THEN 'TABLE' WHEN 'S' THEN 'SEQUENCE' WHEN 'f' THEN 'FUNCTION' ELSE '' END,
                    coalesce(g.rolname::text, 'PUBLIC'), a.privilege_type
             FROM pg_default_acl d CROSS JOIN LATERAL aclexplode(d.defaclacl) a LEFT JOIN pg_roles g ON g.oid = a.grantee
             WHERE d.defaclrole = current_user::regrole AND a.grantee <> d.defaclrole
               AND (d.defaclnamespace = 0 OR d.defaclnamespace = $1::text::regnamespace)",
            &[Some(self.target)],
        )?;
        Ok(rows
            .rows
            .into_iter()
            .map(|r| {
                let mut r = r.into_iter().map(Option::unwrap_or_default);
                (
                    r.next().unwrap_or_default(),
                    r.next().unwrap_or_default(),
                    r.next().unwrap_or_default(),
                )
            })
            .collect())
    }

    fn grants(&mut self, before: &Catalog) -> Result<(), Error> {
        let wanted = self.wanted;
        let defaults = self.default_privileges()?;
        let managed = self.managed;
        // Grants on an object the file does not name are left with it.
        let named = |g: &Grant| match g.kind.as_str() {
            "FUNCTION" => wanted.functions.keys().any(|k| *k == g.object),
            "SEQUENCE" => wanted.sequences.contains_key(&g.object),
            _ => wanted.tables.contains_key(&g.object) || wanted.views.contains_key(&g.object),
        };
        // The schema as the statements above left it.
        let after = |run: &mut Self| -> Result<Catalog, PgError> {
            if run.execute {
                catalog::read(run.c, run.target)
            } else {
                Ok(before.clone())
            }
        };
        let now = after(self)?;
        let revoke: Vec<Grant> = now
            .grants
            .difference(&wanted.grants)
            .filter(|g| {
                managed.contains(&g.role)
                    && named(g)
                    && !(g.column.is_empty()
                        && !g.grantable
                        && defaults.contains(&(
                            g.kind.clone(),
                            g.role.clone(),
                            g.privilege.clone(),
                        )))
            })
            .cloned()
            .collect();
        let units = privilege_units("REVOKE", "FROM", &revoke);
        self.phase(units, false)?;

        let now = after(self)?;
        let grant: Vec<Grant> = wanted
            .grants
            .difference(&now.grants)
            // The wanted schema also carries Postgres' own defaults, which the file did not write.
            .filter(|g| managed.contains(&g.role))
            .cloned()
            .collect();
        let units = privilege_units("GRANT", "TO", &grant);
        self.phase(units, false)
    }
}

/// One statement per object, role and grant option.
fn privilege_units(verb: &str, preposition: &str, grants: &[Grant]) -> Vec<Unit> {
    let mut groups: BTreeMap<(&str, &str, &str, bool), Vec<String>> = BTreeMap::new();
    for g in grants {
        let privilege = if g.column.is_empty() {
            g.privilege.clone()
        } else {
            format!("{} ({})", g.privilege, ident(&g.column))
        };
        groups
            .entry((&g.kind, &g.object, &g.role, g.grantable))
            .or_default()
            .push(privilege);
    }
    groups
        .into_iter()
        .map(|((kind, object, role, grantable), privileges)| {
            // A function's object is its signature, already quoted.
            let on = match kind {
                "FUNCTION" => format!("ROUTINE {object}"),
                other => format!("{other} {}", ident(object)),
            };
            let role = if role == "PUBLIC" {
                role.to_string()
            } else {
                ident(role)
            };
            let option = if grantable && verb == "GRANT" {
                " WITH GRANT OPTION"
            } else {
                ""
            };
            Unit::new(
                format!("{} on {object}", verb.to_lowercase()),
                vec![format!(
                    "{verb} {} ON {on} {preposition} {role}{option}",
                    privileges.join(", ")
                )],
            )
        })
        .collect()
}

/// Every view that reads `name`, directly or through another, each after the ones it reads.
fn dependents(live: &Catalog, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut frontier = vec![name.to_string()];
    while let Some(next) = frontier.pop() {
        for (view, v) in &live.views {
            if v.reads.contains(&next) {
                out.retain(|o| o != view);
                out.push(view.clone());
                frontier.push(view.clone());
            }
        }
    }
    out
}

/// A live identity column already owns a sequence of this name.
fn identity_name_taken(live: &Catalog, name: &str) -> bool {
    live.tables.iter().any(|(t, columns)| {
        columns
            .iter()
            .any(|c| !c.identity.is_empty() && name == format!("{t}_{}_seq", c.name))
    })
}

/// Why the live column `l` cannot be made into `w` in place, or `None`.
fn cannot_change(w: &Column, l: &Column) -> Option<String> {
    if w.data_type != l.data_type {
        return Some(format!(
            "its type is {} and the file says {}",
            l.data_type, w.data_type
        ));
    }
    if w.collation != l.collation {
        return Some("its collation differs from the file".into());
    }
    if w.identity != l.identity {
        return Some("its identity differs from the file".into());
    }
    if w.generated != l.generated || !w.generated.is_empty() && w.default != l.default {
        return Some("its generation expression differs from the file".into());
    }
    None
}

/// A column as `CREATE TABLE` or `ADD COLUMN` writes it. `not_null` includes NOT NULL; an added column gets it
/// in a step of its own, so rows that cannot meet it keep the column.
fn clause(c: &Column, not_null: bool) -> String {
    let mut out = format!("{} {}", ident(&c.name), c.data_type);
    if !c.collation.is_empty() {
        out.push_str(&format!(" COLLATE {}", ident(&c.collation)));
    }
    match c.identity.as_str() {
        "a" => out.push_str(" GENERATED ALWAYS AS IDENTITY"),
        "d" => out.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
        _ => {}
    }
    if c.generated == "s" {
        out.push_str(&format!(" GENERATED ALWAYS AS ({}) STORED", c.default));
    } else if !c.default.is_empty() {
        out.push_str(&format!(" DEFAULT {}", c.default));
    }
    if not_null && c.not_null {
        out.push_str(" NOT NULL");
    }
    out
}
