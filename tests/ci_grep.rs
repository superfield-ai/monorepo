use crate::support;
use support::lib_helpers::*;

#[test]

fn ci_grep_reports_the_date_run_and_line_of_every_hit() {
    let (state, root) = ci_log_fixture("grep");

    let report = forge_ci::log::grep(&root, "panicked").unwrap();

    let lines = grep_lines(&root, "panicked", &report);

    assert_eq!(
        lines[0],
        format!(
            "2026-08-22  20260822T141530Z-flaky  stdout  {}",
            "thread 'x' panicked at plan/mod.rs:412"
        )
    );

    assert_eq!(lines[1], format!("1 line(s) in {}", root.display()));

    assert_eq!(lines.len(), 2);

    // The same content as JSON, which is what a caller consumes.

    let json = grep_json(&root, "panicked", &report);

    assert_eq!(json["root"], root.display().to_string());

    assert_eq!(json["pattern"], "panicked");

    assert_eq!(json["unsearched"], serde_json::json!([]));

    let hit = &json["matches"][0];

    assert_eq!(hit["date"], "2026-08-22");

    assert_eq!(hit["run_id"], "20260822T141530Z-flaky");

    assert_eq!(hit["kind"], "stdout");

    assert_eq!(hit["line"], "thread 'x' panicked at plan/mod.rs:412");

    assert!(hit["file"]
        .as_str()
        .unwrap()
        .ends_with("2026/08/22/20260822T141530Z-flaky.jsonl"));

    let _ = std::fs::remove_dir_all(&state);
}

#[test]

fn ci_grep_separates_finding_nothing_from_failing_to_look() {
    let (state, root) = ci_log_fixture("grep-empty");

    let empty = forge_ci::log::grep(&root, "no such thing").unwrap();

    assert_eq!(
        grep_lines(&root, "no such thing", &empty),
        vec![format!(
            "No CI log under {} holds 'no such thing'.",
            root.display()
        )]
    );

    let broken = forge_ci::log::GrepReport {
        matches: empty.matches.clone(),

        unreadable: vec!["cannot read /x.jsonl.gz: gzip -dc failed".to_string()],
    };

    let lines = grep_lines(&root, "no such thing", &broken);

    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("unsearched: cannot read /x.jsonl.gz")),
        "{:?}",
        lines
    );

    assert_eq!(
        grep_json(&root, "no such thing", &broken)["unsearched"],
        serde_json::json!(["cannot read /x.jsonl.gz: gzip -dc failed"])
    );

    let _ = std::fs::remove_dir_all(&state);
}
