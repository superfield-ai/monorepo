// `ci-scheduled-and-tag-triggered-runs`: the `show-plan` view of the runs
// flowd's scheduler fired for this project. Asking is also what names the
// repository to flowd, so a project's schedules start once `show-plan` has
// run against a flowd that knows the request.

/// The `TRIGGERED RUNS` section, or `None` when the project declares no
/// `schedule:` or `on_tag:` profile (flowd is then never asked, and never
/// spawned for it).
pub fn triggered_runs_section(db: &Database) -> Option<Vec<String>> {
    let triggered: Vec<&forge_core::ci_profile::CiProfile> =
        db.ci_profiles().iter().filter(|p| p.is_triggered()).collect();
    if triggered.is_empty() {
        return None;
    }
    let mut lines = vec![format!(
        "TRIGGERED RUNS ({} profile(s) flowd starts by schedule or tag)",
        triggered.len()
    )];
    let Some(repo) = common_repo_root() else {
        lines.push("  not inside a git repository; flowd cannot be told where the profiles live".into());
        return Some(lines);
    };
    let socket = db.config().flowd_socket.value.clone();
    forge_ci::lazy_spawn::ensure_flowd_reachable(&socket);
    let answer = forge_core::bound::triggered_runs(
        &socket,
        &forge_workflow::ledger_project(db),
        &repo,
        db.effective_default_branch(),
        "forgectl show-plan",
    );
    match answer {
        Ok(Some(answer)) => lines.extend(triggered_run_lines(&triggered, &answer.runs)),
        Ok(None) => lines.push(
            "  the running flowd does not know triggered_runs: nothing is scheduled. Restart \
             flowd onto this release."
                .into(),
        ),
        Err(e) => lines.push(format!(
            "  flowd unreachable, so no scheduled run can start or be read: {e}"
        )),
    }
    Some(lines)
}

/// One line per triggered profile from the newest recorded run, plus every
/// failed, missed, refused or errored run after that profile's last pass, so
/// a red nightly stays in view until a run passes again.
pub fn triggered_run_lines(
    profiles: &[&forge_core::ci_profile::CiProfile],
    runs: &[forge_core::bound::wire::TriggeredRunLine],
) -> Vec<String> {
    let mut lines = Vec::new();
    for profile in profiles {
        let trigger = profile
            .schedule
            .as_deref()
            .map(|s| format!("schedule {s}"))
            .or_else(|| profile.on_tag.as_deref().map(|t| format!("on tag {t}")))
            .unwrap_or_default();
        let mine: Vec<_> = runs.iter().filter(|r| r.profile == profile.name).collect();
        let since_pass: Vec<_> = mine
            .iter()
            .rev()
            .take_while(|r| r.needs_attention())
            .collect();
        match mine.last() {
            None => lines.push(format!("  {} ({trigger}): no run yet", profile.name)),
            Some(last) if !last.needs_attention() => lines.push(format!(
                "  {} ({trigger}): passed at {} on {} ({}) log {}",
                profile.name,
                last.ts,
                short(&last.sha),
                last.trigger,
                last.log
            )),
            Some(_) => {
                lines.push(format!(
                    "  {} ({trigger}): {} run(s) need attention since its last pass",
                    profile.name,
                    since_pass.len()
                ));
                for run in since_pass.iter().rev() {
                    let mut line = format!(
                        "    {} at {} on {} ({})",
                        run.outcome.to_uppercase(),
                        run.ts,
                        short(&run.sha),
                        run.trigger
                    );
                    if let Some(code) = run.exit_code {
                        line.push_str(&format!(" exit {code}"));
                    }
                    if !run.detail.is_empty() {
                        line.push_str(&format!(": {}", run.detail));
                    }
                    if !run.log.is_empty() {
                        line.push_str(&format!(" log {}", run.log));
                    }
                    lines.push(line);
                }
            }
        }
    }
    lines
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// The main checkout's root, also from a linked worktree: a worktree can be
/// removed, and flowd keeps watching the path it was given.
fn common_repo_root() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    common.parent().map(|p| p.display().to_string())
}

// `ci-scheduled-and-tag-triggered-runs`: `show-plan` names every failed or
// missed scheduled run until the profile passes again. A unit test of the
// library, not a module of the `library` test executable, so it does not
// count against that executable's debug-info budget.
#[cfg(test)]
mod triggered_runs_view_tests {
    use forge_core::bound::wire::TriggeredRunLine;
    use forge_core::ci_profile::CiProfile;

    fn profile(name: &str, schedule: Option<&str>, on_tag: Option<&str>) -> CiProfile {
        CiProfile {
            name: name.into(),
            when_only: vec![],
            command: "c".into(),
            schedule: schedule.map(Into::into),
            on_tag: on_tag.map(Into::into),
            secrets: vec![],
            capabilities: vec![],
        }
    }

    fn run(profile: &str, outcome: &str, ts: &str) -> TriggeredRunLine {
        TriggeredRunLine {
            ts: ts.into(),
            project: "p".into(),
            profile: profile.into(),
            trigger: "schedule every 1m".into(),
            due_minute: Some(1),
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            run_id: format!("r-{ts}"),
            outcome: outcome.into(),
            exit_code: (outcome == "failed").then_some(1),
            log: format!("/logs/{ts}.log"),
            detail: if outcome == "missed" {
                "1 scheduled run(s) did not start on time".into()
            } else {
                String::new()
            },
        }
    }

    #[test]
    fn a_failed_and_a_missed_run_since_the_last_pass_are_both_named_with_their_logs() {
        let nightly = profile("nightly", Some("daily 02:00"), None);
        let publish = profile("publish", None, Some("v*"));
        let runs = vec![
            run("nightly", "failed", "10"),
            run("nightly", "passed", "20"),
            run("nightly", "missed", "30"),
            run("nightly", "failed", "40"),
        ];
        let lines = super::triggered_run_lines(&[&nightly, &publish], &runs);
        let text = lines.join("\n");
        assert!(
            text.contains("nightly (schedule daily 02:00): 2 run(s) need attention"),
            "{text}"
        );
        assert!(text.contains("MISSED at 30"), "{text}");
        assert!(text.contains("did not start on time"), "{text}");
        assert!(text.contains("FAILED at 40 on 0123456789ab"), "{text}");
        assert!(text.contains("exit 1 log /logs/40.log"), "{text}");
        // The failure before the last pass is history, not news.
        assert!(!text.contains("FAILED at 10"), "{text}");
        assert!(text.contains("publish (on tag v*): no run yet"), "{text}");
    }

    #[test]
    fn a_profile_whose_newest_run_passed_shows_one_line() {
        let nightly = profile("nightly", Some("every 1m"), None);
        let runs = vec![run("nightly", "failed", "1"), run("nightly", "passed", "2")];
        let lines = super::triggered_run_lines(&[&nightly], &runs);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("passed at 2"), "{}", lines[0]);
    }
}
