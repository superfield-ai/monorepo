//! `melt prune report`: the pruning candidate report from the analytics database (blueprint PRUNE-D-001).
//!
//! `melt prune report --port N [--host H] [--user U] [--database D] [--lookback-days N] [--source DIR]
//!  [--shipped a,b] [--in-pipeline a,b]`. The reader's password is the first line of standard input. `--source` is
//! scanned for `DORMANT_BY_DESIGN` comments, and one that is malformed stops the report, because skipping it could
//! let a protected feature be listed as a candidate.

use melt_core::Redacted;
use melt_data::prune::{parse_annotations, report, Annotation, Entry, Report};
use melt_pg::{ConnectOptions, Pool};
use std::fs;
use std::path::Path;
use std::time::Duration;

const MAX_SOURCE_FILES: usize = 20_000;

fn list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Annotations from every `.rs`, `.toml`, `.ts`, `.js`, and `.sql` file under `dir`, skipping build output.
fn scan(dir: &Path) -> Result<Vec<Annotation>, String> {
    scan_with_limit(dir, MAX_SOURCE_FILES)
}

fn scan_with_limit(dir: &Path, max_files: usize) -> Result<Vec<Annotation>, String> {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut files = 0usize;
    while let Some(d) = stack.pop() {
        let rd = fs::read_dir(&d).map_err(|e| format!("cannot read {}: {e}", d.display()))?;
        for e in rd.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name != "target" && name != "node_modules" && !name.starts_with('.') {
                    stack.push(path);
                }
            } else if matches!(
                path.extension().and_then(|x| x.to_str()),
                Some("rs" | "toml" | "ts" | "js" | "sql")
            ) {
                files += 1;
                if files > max_files {
                    return Err(format!(
                        "more than {max_files} source files under {}",
                        dir.display()
                    ));
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                match parse_annotations(&text) {
                    Ok(v) => found.extend(v),
                    Err(ps) => {
                        problems.extend(ps.into_iter().map(|p| format!("{}: {p}", path.display())))
                    }
                }
            }
        }
    }
    if problems.is_empty() {
        Ok(found)
    } else {
        Err(format!(
            "dormant-by-design annotations are malformed:\n{}",
            problems.join("\n")
        ))
    }
}

fn describe(e: &Entry) -> String {
    let mut out = format!("  {}\n", e.feature);
    for s in &e.surfaces {
        let last = s
            .last_seen
            .map(|t| t.to_string())
            .unwrap_or_else(|| "never".into());
        out.push_str(&format!(
            "    {:<5} {:<40} uses in window: {:<6} last seen: {last}\n",
            s.kind.name(),
            s.surface,
            s.count
        ));
    }
    out
}

/// The report as text, one section per outcome. Empty sections are said to be empty, so nothing looks missing.
pub fn render(r: &Report) -> String {
    let mut out = format!(
        "Pruning report at {} over {} days\n\n",
        r.generated_at, r.lookback_days
    );
    out.push_str(&format!(
        "Candidates ({}): unused on every surface for the whole window\n",
        r.candidates.len()
    ));
    r.candidates.iter().for_each(|e| out.push_str(&describe(e)));
    out.push_str(&format!(
        "\nDormant by design ({}): protected until their dependency ships\n",
        r.dormant.len()
    ));
    r.dormant.iter().for_each(|e| out.push_str(&describe(e)));
    out.push_str(&format!(
        "\nBlocked ({}): cannot be judged yet\n",
        r.blocked.len()
    ));
    for (f, why) in &r.blocked {
        out.push_str(&format!("  {f}: {why}\n"));
    }
    out.push_str(&format!(
        "\nActive ({}): {}\n",
        r.active.len(),
        r.active.join(", ")
    ));
    out.push_str(&format!(
        "In the pipeline ({}): {}\n",
        r.in_pipeline.len(),
        r.in_pipeline.join(", ")
    ));
    out
}

pub fn cli(args: &[String], input: &str, now: u64) -> Result<String, String> {
    let (mut host, mut user, mut database) = (
        "127.0.0.1".to_string(),
        "postgres".to_string(),
        "superfield_analytics".to_string(),
    );
    let (mut port, mut days, mut source) = (None::<u16>, 90u32, None::<String>);
    let (mut shipped, mut pipeline) = (Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = |n: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{n} needs a value"))
        };
        match flag.as_str() {
            "--host" => host = value("--host")?,
            "--user" => user = value("--user")?,
            "--database" => database = value("--database")?,
            "--source" => source = Some(value("--source")?),
            "--shipped" => shipped = list(&value("--shipped")?),
            "--in-pipeline" => pipeline = list(&value("--in-pipeline")?),
            "--port" => {
                port = Some(
                    value("--port")?
                        .parse()
                        .map_err(|_| "--port must be a number from 1 to 65535")?,
                )
            }
            "--lookback-days" => {
                days = value("--lookback-days")?
                    .parse()
                    .map_err(|_| "--lookback-days must be a whole number")?
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    let port = port.filter(|p| *p > 0).ok_or("--port is required")?;
    if days == 0 || days > 3650 {
        return Err("--lookback-days must be between 1 and 3650".into());
    }
    let password = input
        .lines()
        .next()
        .filter(|l| !l.is_empty())
        .ok_or("the database password must be the first line of standard input")?;
    let annotations = match source {
        Some(dir) => scan(Path::new(&dir))?,
        None => Vec::new(),
    };
    let pool = Pool::new(
        ConnectOptions {
            host,
            port,
            user,
            password: Redacted::new(password.to_string()),
            database,
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        },
        1,
    );
    let r = report(&pool, now, days, &annotations, &shipped, &pipeline)
        .map_err(|e| format!("cannot read the analytics database: {e}"))?;
    Ok(render(&r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use melt_data::init::{default_roles, run, InitPlan};
    use melt_data::prune::{apply, declare_surface, SurfaceKind, UsageRecorder};
    use melt_pg::Connection;
    use melt_runtime::testpg::{start, TestPg, DATABASE, USER};

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    fn opts(pg: &TestPg, user: &str, pw: &str, db: &str) -> ConnectOptions {
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: user.into(),
            password: Redacted::new(pw.into()),
            database: db.into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        }
    }

    fn a(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("melt-prune-cmd-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_command_line_refuses_bad_input() {
        for (label, args, stdin, want) in [
            ("no port", a(&[]), "pw\n", "--port is required"),
            (
                "port zero",
                a(&["--port", "0"]),
                "pw\n",
                "--port is required",
            ),
            ("port text", a(&["--port", "x"]), "pw\n", "--port must be"),
            (
                "days zero",
                a(&["--port", "5", "--lookback-days", "0"]),
                "pw\n",
                "between 1 and 3650",
            ),
            (
                "days huge",
                a(&["--port", "5", "--lookback-days", "3651"]),
                "pw\n",
                "between 1 and 3650",
            ),
            (
                "days text",
                a(&["--port", "5", "--lookback-days", "x"]),
                "pw\n",
                "--lookback-days must",
            ),
            (
                "no password",
                a(&["--port", "5"]),
                "",
                "password must be the first line",
            ),
            (
                "empty password",
                a(&["--port", "5"]),
                "\n",
                "password must be the first line",
            ),
            (
                "unknown",
                a(&["--port", "5", "--nope"]),
                "pw\n",
                "unknown option --nope",
            ),
            (
                "no value",
                a(&["--source"]),
                "pw\n",
                "--source needs a value",
            ),
        ] {
            let e = cli(&args, stdin, NOW).unwrap_err();
            assert!(e.contains(want), "{label}: {e}");
        }
    }

    #[test]
    fn a_malformed_annotation_anywhere_under_the_source_stops_the_report() {
        let dir = scratch("bad-note");
        fs::create_dir_all(dir.join("crates/x/src")).unwrap();
        fs::write(
            dir.join("crates/x/src/lib.rs"),
            "// DORMANT_BY_DESIGN feature=a depends_on=b\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("target/skip.rs"), "// DORMANT_BY_DESIGN broken\n").unwrap();
        let e = scan(&dir).unwrap_err();
        assert!(
            e.contains("malformed") && e.contains("lib.rs: line 1") && !e.contains("skip.rs"),
            "{e}"
        );
        let _ = fs::remove_dir_all(&dir);
        assert!(scan(Path::new("/definitely/not/here"))
            .unwrap_err()
            .contains("cannot read"));
    }

    #[test]
    fn good_annotations_are_collected_from_every_source_kind() {
        let dir = scratch("good-note");
        fs::write(
            dir.join("a.rs"),
            "// DORMANT_BY_DESIGN feature=a depends_on=x reviewed_at=2026-08-01\n",
        )
        .unwrap();
        fs::write(
            dir.join("b.toml"),
            "# DORMANT_BY_DESIGN feature=b depends_on=y reviewed_at=2026-08-02\n",
        )
        .unwrap();
        fs::write(
            dir.join("c.sql"),
            "-- DORMANT_BY_DESIGN feature=c depends_on=z reviewed_at=2026-08-03\n",
        )
        .unwrap();
        fs::write(
            dir.join("d.txt"),
            "// DORMANT_BY_DESIGN feature=ignored depends_on=z reviewed_at=2026-08-03\n",
        )
        .unwrap();
        let mut names: Vec<String> = scan(&dir).unwrap().into_iter().map(|n| n.feature).collect();
        names.sort();
        assert_eq!(names, ["a", "b", "c"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tree_with_too_many_source_files_is_refused_and_the_limit_is_inclusive() {
        let dir = scratch("many");
        for n in 0..4 {
            fs::write(dir.join(format!("f{n}.rs")), "fn a() {}\n").unwrap();
        }
        assert!(scan_with_limit(&dir, 3)
            .unwrap_err()
            .contains("more than 3 source files"));
        assert!(
            scan_with_limit(&dir, 4).is_ok(),
            "exactly the limit is allowed"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comma_lists_are_trimmed_and_drop_empty_items() {
        assert_eq!(list(" a , b ,, c,"), ["a", "b", "c"]);
        assert_eq!(list(""), Vec::<String>::new());
        assert_eq!(list(" , "), Vec::<String>::new());
    }

    #[test]
    fn the_report_is_rendered_in_sections_and_says_when_a_section_is_empty() {
        let r = Report {
            generated_at: 5,
            lookback_days: 90,
            ..Default::default()
        };
        let text = render(&r);
        for want in [
            "Candidates (0)",
            "Dormant by design (0)",
            "Blocked (0)",
            "Active (0)",
            "In the pipeline (0)",
            "over 90 days",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
    }

    #[test]
    fn the_command_reports_a_real_analytics_database_end_to_end() {
        let pg = start();
        let roles = default_roles()
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let mut admin =
            Connection::connect(&opts(&pg, USER, &pg.password, "superfield_analytics")).unwrap();
        apply(&mut admin).unwrap();
        let old = NOW - 200 * DAY;
        for (feature, surfaces) in [
            (
                "stale-export",
                [
                    ("button:export", SurfaceKind::Ui),
                    ("GET /export", SurfaceKind::Api),
                ],
            ),
            (
                "busy-search",
                [
                    ("button:search", SurfaceKind::Ui),
                    ("GET /search", SurfaceKind::Api),
                ],
            ),
            (
                "dormant-sync",
                [
                    ("button:sync", SurfaceKind::Ui),
                    ("GET /sync", SurfaceKind::Api),
                ],
            ),
        ] {
            let rec = UsageRecorder::new(Pool::new(
                opts(&pg, "analytics_w", "pw", "superfield_analytics"),
                1,
            ));
            for (s, k) in surfaces {
                declare_surface(&mut admin, feature, s, k, old).unwrap();
                rec.record(feature, s, old, true).unwrap();
            }
        }
        UsageRecorder::new(Pool::new(
            opts(&pg, "analytics_w", "pw", "superfield_analytics"),
            1,
        ))
        .record("busy-search", "GET /search", NOW - DAY, false)
        .unwrap();
        // A source tree with one dormant annotation reviewed 10 days ago.
        let dir = scratch("e2e");
        let day = (NOW / DAY) as i64 - 10;
        let z = day + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        fs::write(dir.join("lib.rs"), format!("// DORMANT_BY_DESIGN feature=dormant-sync depends_on=billing-v2 reviewed_at={y:04}-{m:02}-{d:02}\n")).unwrap();
        let args = a(&[
            "--host",
            pg.host,
            "--port",
            &pg.port.to_string(),
            "--user",
            USER,
            "--source",
            &dir.display().to_string(),
        ]);
        let text = cli(&args, &format!("{}\n", pg.password), NOW).unwrap();
        assert!(
            text.contains("Candidates (1)") && text.contains("stale-export"),
            "{text}"
        );
        assert!(
            text.contains("last seen: never"),
            "a surface with no real use says never: {text}"
        );
        assert!(
            text.contains("Dormant by design (1)") && text.contains("dormant-sync"),
            "{text}"
        );
        assert!(text.contains("Active (1): busy-search"), "{text}");
        // The dependency has shipped, so the protection ends, and a feature already in the pipeline is not proposed.
        let args2 = a(&[
            "--host",
            pg.host,
            "--port",
            &pg.port.to_string(),
            "--user",
            USER,
            "--source",
            &dir.display().to_string(),
            "--shipped",
            "billing-v2",
            "--in-pipeline",
            "stale-export",
        ]);
        let text2 = cli(&args2, &format!("{}\n", pg.password), NOW).unwrap();
        assert!(
            text2.contains("Candidates (1)")
                && text2.contains("dormant-sync")
                && text2.contains("In the pipeline (1): stale-export"),
            "{text2}"
        );
        // A wrong password is a clean error, never a panic or a leak.
        let e = cli(&args, "wrong-password-value\n", NOW).unwrap_err();
        assert!(
            e.contains("cannot read the analytics database") && !e.contains("wrong-password-value"),
            "{e}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
