//! Usage signals and the pruning candidate report (blueprint PRUNE-P-001, P-002, P-006, D-001, D-004, C-001, C-003).
//!
//! Every feature surface is declared once (feature, surface, and kind: ui, api, role, or page). Surfaces record usage
//! events through the insert-only analytics role. An event holds no person: only the feature, the surface, and the time.
//! The report lists a feature as a candidate only when every one of its surfaces was observed and none was used in the
//! whole lookback window. Anything less is `blocked` with a reason, because "untracked" is not "unused".
//!
//! Dormant features carry a comment such as
//! `// DORMANT_BY_DESIGN feature=orders-export depends_on=billing-v2 reviewed_at=2026-08-01`.
//! It protects the feature from pruning until the named dependency ships, and it goes stale after 180 days without review.

use melt_pg::{Connection, PgError, Pool};
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

pub const DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS usage_surfaces (
        feature      TEXT NOT NULL CHECK (feature ~ '^[a-z][a-z0-9_.-]{0,63}$'),
        surface      TEXT NOT NULL CHECK (surface ~ '^[A-Za-z0-9_./:{}-]{1,64}( [A-Za-z0-9_./:{}-]{1,64}){0,3}$'),
        surface_type TEXT NOT NULL CHECK (surface_type IN ('ui', 'api', 'role', 'page')),
        declared_at  BIGINT NOT NULL,
        PRIMARY KEY (feature, surface)
    )",
    "CREATE TABLE IF NOT EXISTS usage_events (
        id        BIGSERIAL PRIMARY KEY,
        feature   TEXT NOT NULL,
        surface   TEXT NOT NULL,
        at        BIGINT NOT NULL,
        synthetic BOOLEAN NOT NULL DEFAULT false,
        FOREIGN KEY (feature, surface) REFERENCES usage_surfaces (feature, surface)
    )",
    "CREATE INDEX IF NOT EXISTS usage_events_lookup ON usage_events (feature, surface, at)",
    // Default privileges let the insert-only role insert into every table. Declaring a surface is a deploy step,
    // so a trigger (which survives a re-grant) refuses it for any role but the table's owner, the admin. The check is
    // by ownership, not by the recorder's name, because the name is the deployment's to choose.
    "CREATE OR REPLACE FUNCTION usage_surfaces_deploy_only() RETURNS trigger AS $$
     BEGIN
       IF NOT pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = TG_RELID), 'USAGE') THEN
         RAISE EXCEPTION 'surfaces are declared by the deploy, not by the recorder' USING ERRCODE = '42501';
       END IF;
       RETURN NEW;
     END $$ LANGUAGE plpgsql",
    "CREATE OR REPLACE TRIGGER usage_surfaces_deploy_only_trg BEFORE INSERT ON usage_surfaces FOR EACH ROW EXECUTE FUNCTION usage_surfaces_deploy_only()",
];

/// Layer-two DDL for the analytics database. Run as the admin there. The insert-only role gets its rights from `init`.
pub fn apply(admin: &mut Connection) -> Result<(), PgError> {
    for sql in DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SurfaceKind {
    Ui,
    Api,
    Role,
    Page,
}

impl SurfaceKind {
    pub fn name(self) -> &'static str {
        match self {
            SurfaceKind::Ui => "ui",
            SurfaceKind::Api => "api",
            SurfaceKind::Role => "role",
            SurfaceKind::Page => "page",
        }
    }

    fn parse(s: &str) -> Option<SurfaceKind> {
        Some(match s {
            "ui" => SurfaceKind::Ui,
            "api" => SurfaceKind::Api,
            "role" => SurfaceKind::Role,
            "page" => SurfaceKind::Page,
            _ => return None,
        })
    }
}

/// Declare a surface. A deploy step, run as the admin. Declaring it twice is refused.
pub fn declare_surface(
    admin: &mut Connection,
    feature: &str,
    surface: &str,
    kind: SurfaceKind,
    declared_at: u64,
) -> Result<(), PgError> {
    admin
        .query(
            "insert into usage_surfaces (feature, surface, surface_type, declared_at) values ($1, $2, $3, $4::bigint)",
            &[Some(feature), Some(surface), Some(kind.name()), Some(&declared_at.to_string())],
        )
        .map(|_| ())
}

/// Records events as the insert-only analytics role.
pub struct UsageRecorder {
    pool: Pool,
    wait: Duration,
}

impl UsageRecorder {
    /// `pool` connects as `analytics_w` to the analytics database.
    pub fn new(pool: Pool) -> UsageRecorder {
        UsageRecorder {
            pool,
            wait: Duration::from_secs(5),
        }
    }

    /// One use of one surface. A surface that was never declared is refused by the database.
    /// `synthetic` marks a coverage check or a probe. It proves instrumentation and never counts as real use.
    pub fn record(
        &self,
        feature: &str,
        surface: &str,
        at: u64,
        synthetic: bool,
    ) -> Result<(), PgError> {
        self.pool.get(self.wait)?.query(
            "insert into usage_events (feature, surface, at, synthetic) values ($1, $2, $3::bigint, $4::boolean)",
            &[Some(feature), Some(surface), Some(&at.to_string()), Some(if synthetic { "true" } else { "false" })],
        )?;
        Ok(())
    }
}

// ---- the dormant-by-design annotation ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub feature: String,
    pub depends_on: String,
    /// Days since 1970-01-01.
    pub reviewed_day: i64,
    pub line: usize,
}

/// Days from 1970-01-01 to a calendar date, or None if the date does not exist.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][(m - 1) as usize];
    if d > dim {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn parse_date(s: &str) -> Option<i64> {
    let mut it = s.split('-');
    let (y, m, d) = (it.next()?, it.next()?, it.next()?);
    if it.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    days_from_civil(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)
}

#[derive(Debug, PartialEq, Eq)]
pub struct AnnotationProblem {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for AnnotationProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Find every `DORMANT_BY_DESIGN` comment in `source`. Any malformed one is a problem, never silently skipped,
/// because a skipped annotation would let a protected feature be pruned.
pub fn parse_annotations(source: &str) -> Result<Vec<Annotation>, Vec<AnnotationProblem>> {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for (i, text) in source.lines().enumerate() {
        let line = i + 1;
        let Some(at) = text.find("DORMANT_BY_DESIGN") else {
            continue;
        };
        let before = text[..at].trim_end();
        if !(before.ends_with("//")
            || before.ends_with('#')
            || before.ends_with("/*")
            || before.ends_with("--"))
        {
            problems.push(AnnotationProblem {
                line,
                message: "DORMANT_BY_DESIGN must follow a comment marker".into(),
            });
            continue;
        }
        let (mut feature, mut depends_on, mut reviewed) = (None, None, None);
        let mut bad = None;
        for word in text[at + "DORMANT_BY_DESIGN".len()..].split_whitespace() {
            let word = word.trim_end_matches("*/");
            if word.is_empty() {
                continue;
            }
            match word.split_once('=') {
                Some(("feature", v)) if feature.is_none() => feature = Some(v.to_string()),
                Some(("depends_on", v)) if depends_on.is_none() => depends_on = Some(v.to_string()),
                Some(("reviewed_at", v)) if reviewed.is_none() => reviewed = Some(v.to_string()),
                _ => bad = Some(format!("unexpected or repeated field {word:?}")),
            }
        }
        let mut fail = |m: &str| {
            problems.push(AnnotationProblem {
                line,
                message: m.into(),
            })
        };
        if let Some(m) = bad {
            fail(&m);
            continue;
        }
        let (Some(feature), Some(depends_on), Some(reviewed)) = (feature, depends_on, reviewed)
        else {
            fail("needs feature, depends_on, and reviewed_at");
            continue;
        };
        if feature.is_empty() || depends_on.is_empty() {
            fail("feature and depends_on may not be empty");
            continue;
        }
        let Some(reviewed_day) = parse_date(&reviewed) else {
            fail("reviewed_at must be a real date as YYYY-MM-DD");
            continue;
        };
        found.push(Annotation {
            feature,
            depends_on,
            reviewed_day,
            line,
        });
    }
    if problems.is_empty() {
        Ok(found)
    } else {
        Err(problems)
    }
}

pub const REVIEW_DAYS: i64 = 180;

// ---- the report -----------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceUsage {
    pub surface: String,
    pub kind: SurfaceKind,
    pub count: u64,
    pub last_seen: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub feature: String,
    pub surfaces: Vec<SurfaceUsage>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub generated_at: u64,
    pub lookback_days: u32,
    /// Unused on every surface for the whole window, observed on at least two kinds of surface.
    pub candidates: Vec<Entry>,
    /// Unused, but protected by a current dormant-by-design annotation.
    pub dormant: Vec<Entry>,
    /// Cannot be judged yet, and why.
    pub blocked: Vec<(String, String)>,
    /// Used in the window.
    pub active: Vec<String>,
    /// Already in the pruning pipeline, so not proposed again.
    pub in_pipeline: Vec<String>,
}

const DAY: u64 = 86_400;

/// Build the report. `reader` needs SELECT on the analytics tables. `shipped` names dependencies that have released.
pub fn report(
    reader: &Pool,
    now: u64,
    lookback_days: u32,
    annotations: &[Annotation],
    shipped: &[String],
    in_pipeline: &[String],
) -> Result<Report, PgError> {
    let window_start = now.saturating_sub(u64::from(lookback_days) * DAY);
    let mut c = reader.get(Duration::from_secs(5))?;
    // Both bounds are integers, so formatting them into the text cannot inject anything.
    let sql = format!(
        "select s.feature, s.surface, s.surface_type, s.declared_at::text,
                count(e.id) filter (where not e.synthetic and e.at >= {window_start} and e.at <= {now})::text,
                max(e.at) filter (where not e.synthetic)::text,
                count(e.id)::text,
                min(e.at)::text
         from usage_surfaces s left join usage_events e on e.feature = s.feature and e.surface = s.surface
         group by s.feature, s.surface, s.surface_type, s.declared_at order by s.feature, s.surface"
    );
    let rows = c.query(&sql, &[])?.rows;
    let mut out = Report {
        generated_at: now,
        lookback_days,
        ..Default::default()
    };
    let today = (now / DAY) as i64;

    // Group by feature. Rows arrive ordered by feature.
    let mut i = 0;
    while i < rows.len() {
        let feature = rows[i][0].clone().unwrap_or_default();
        let mut j = i;
        let mut surfaces = Vec::new();
        let (mut all_seen, mut youngest_declared, mut youngest_first_event, mut unseen) =
            (true, 0u64, 0u64, None);
        while j < rows.len() && rows[j][0].as_deref() == Some(feature.as_str()) {
            let r = &rows[j];
            let text = |k: usize| r[k].clone().unwrap_or_default();
            let num = |k: usize| r[k].as_deref().and_then(|v| v.parse::<u64>().ok());
            let total_events = num(6).unwrap_or(0);
            if total_events == 0 {
                all_seen = false;
                unseen.get_or_insert(text(1));
            }
            youngest_declared = youngest_declared.max(num(3).unwrap_or(0));
            youngest_first_event = youngest_first_event.max(num(7).unwrap_or(0));
            surfaces.push(SurfaceUsage {
                surface: text(1),
                kind: SurfaceKind::parse(&text(2)).unwrap_or(SurfaceKind::Ui),
                count: num(4).unwrap_or(0),
                last_seen: num(5),
            });
            j += 1;
        }
        i = j;
        let entry = Entry {
            feature: feature.clone(),
            surfaces,
        };
        if in_pipeline.contains(&feature) {
            out.in_pipeline.push(feature);
            continue;
        }
        if lookback_days == 0 {
            out.blocked
                .push((feature, "lookback window must be at least one day".into()));
            continue;
        }
        // Real use in the window settles it, whatever else is unknown. A feature in use is never a candidate,
        // so a silent or recently added surface must not hide that behind a "blocked" verdict.
        if entry.surfaces.iter().any(|s| s.count > 0) {
            out.active.push(feature);
            continue;
        }
        if !all_seen {
            out.blocked.push((
                feature,
                format!(
                    "surface {} has never emitted an event, so it is not instrumented",
                    unseen.unwrap_or_default()
                ),
            ));
            continue;
        }
        let kinds: BTreeSet<SurfaceKind> = entry.surfaces.iter().map(|s| s.kind).collect();
        if kinds.len() < 2 {
            out.blocked.push((
                feature,
                "needs at least two independent kinds of surface before it can be judged".into(),
            ));
            continue;
        }
        if youngest_declared > window_start || youngest_first_event > window_start {
            out.blocked.push((feature, "a surface was declared or first observed inside the lookback window, so the window is not fully observed".into()));
            continue;
        }
        let notes: Vec<_> = annotations
            .iter()
            .filter(|a| a.feature == feature && !shipped.contains(&a.depends_on))
            .collect();
        if notes.is_empty() {
            out.candidates.push(entry);
        } else if notes
            .iter()
            .any(|a| a.reviewed_day <= today && today - a.reviewed_day <= REVIEW_DAYS)
        {
            out.dormant.push(entry);
        } else {
            out.blocked.push((
                feature,
                "its dormant-by-design annotation has not been reviewed in 180 days".into(),
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_convert_and_bad_dates_are_refused() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(1970, 1, 2), Some(1));
        assert_eq!(days_from_civil(1969, 12, 31), Some(-1));
        assert_eq!(days_from_civil(2000, 3, 1), Some(11_017));
        assert_eq!(days_from_civil(2026, 9, 29), Some(20_725));
        assert_eq!(days_from_civil(2024, 2, 29), Some(19_782));
        for (y, m, d) in [
            (2023, 2, 29),
            (1900, 2, 29),
            (2026, 13, 1),
            (2026, 0, 1),
            (2026, 4, 31),
            (2026, 1, 0),
        ] {
            assert_eq!(days_from_civil(y, m, d), None, "{y}-{m}-{d}");
        }
        assert!(
            days_from_civil(2000, 2, 29).is_some(),
            "2000 is a leap year"
        );
        assert_eq!(parse_date("2026-09-29"), Some(20_725));
        for bad in [
            "2026-9-29",
            "26-09-29",
            "2026/09/29",
            "2026-09-29-1",
            "2026-02-30",
            "",
        ] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn annotations_in_common_comment_styles_are_found() {
        let src = "fn a() {}\n// DORMANT_BY_DESIGN feature=orders-export depends_on=billing-v2 reviewed_at=2026-08-01\nfn b() {}\n# DORMANT_BY_DESIGN feature=x depends_on=y reviewed_at=2026-01-31\n/* DORMANT_BY_DESIGN feature=z depends_on=w reviewed_at=2026-02-28 */\n-- DORMANT_BY_DESIGN feature=q depends_on=r reviewed_at=2026-03-01\n";
        let found = parse_annotations(src).unwrap();
        assert_eq!(found.len(), 4);
        assert_eq!(
            (
                found[0].feature.as_str(),
                found[0].depends_on.as_str(),
                found[0].line
            ),
            ("orders-export", "billing-v2", 2)
        );
        assert_eq!(found[1].line, 4);
        assert_eq!(found[2].feature, "z");
        assert_eq!(found[3].feature, "q");
        assert_eq!(parse_annotations("no notes here\n").unwrap(), vec![]);
    }

    #[test]
    fn a_malformed_annotation_is_a_problem_never_skipped() {
        let cases = [
            (
                "// DORMANT_BY_DESIGN feature=a depends_on=b",
                "needs feature",
            ),
            (
                "// DORMANT_BY_DESIGN feature=a depends_on=b reviewed_at=2026-02-30",
                "real date",
            ),
            (
                "// DORMANT_BY_DESIGN feature=a depends_on= reviewed_at=2026-01-01",
                "empty",
            ),
            (
                "// DORMANT_BY_DESIGN feature= depends_on=b reviewed_at=2026-01-01",
                "empty",
            ),
            (
                "// DORMANT_BY_DESIGN feature=a depends_on=b reviewed_at=2026-01-01 extra=1",
                "unexpected",
            ),
            (
                "// DORMANT_BY_DESIGN feature=a feature=b depends_on=b reviewed_at=2026-01-01",
                "repeated",
            ),
            (
                "let s = \"DORMANT_BY_DESIGN feature=a depends_on=b reviewed_at=2026-01-01\";",
                "comment marker",
            ),
        ];
        for (src, want) in cases {
            let e = parse_annotations(src).unwrap_err();
            assert_eq!(e.len(), 1, "{src}");
            assert!(e[0].message.contains(want), "{src}: {}", e[0]);
            assert_eq!(e[0].line, 1);
        }
        // One bad annotation among good ones still fails the scan, and names its line.
        let mixed = "// DORMANT_BY_DESIGN feature=a depends_on=b reviewed_at=2026-01-01\n// DORMANT_BY_DESIGN feature=c\n";
        let e = parse_annotations(mixed).unwrap_err();
        assert_eq!(e[0].line, 2);
    }
}
