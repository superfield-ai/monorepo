use crate::support;
use support::lib_helpers::*;

#[test]

fn the_spec_capability_lists_every_spec_setter_and_only_those() {
    let listed = Capability::Spec.commands();

    let listed: Vec<&str> = listed.iter().map(String::as_str).collect();

    assert_eq!(
        listed,
        vec![
            "set-criteria",
            "set-test-plan",
            "set-handoff",
            "set-problem",
            "set-kind",
            "set-risk",
            "set-spec-quality",
            "set-touchpoints",
            "set-test-surfaces",
            "add-checklist-group",
            "add-checklist-item",
        ]
    );
}

#[test]

fn caps_unset_grants_spec_and_plan_but_not_replan() {
    let caps = parse_caps(None).unwrap();

    assert!(caps.contains(&Capability::Spec));

    assert!(caps.contains(&Capability::Plan));

    assert!(!caps.contains(&Capability::Replan));
}

#[test]

fn caps_set_but_empty_grants_nothing() {
    // Distinct from unset: an explicit empty value is the read-only posture,

    // not "I forgot to configure this".

    assert_eq!(parse_caps(Some("")).unwrap(), Vec::new());
}

#[test]

fn caps_all_grants_everything() {
    assert_eq!(parse_caps(Some("all")).unwrap(), ALL_CAPS.to_vec());

    // `all` wins wherever it appears in the list.

    assert_eq!(parse_caps(Some("spec,all")).unwrap(), ALL_CAPS.to_vec());
}

#[test]

fn caps_parse_accepts_commas_spaces_and_case() {
    let caps = parse_caps(Some("Spec, REPLAN plan")).unwrap();

    assert_eq!(
        caps,
        vec![Capability::Spec, Capability::Plan, Capability::Replan]
    );
}

#[test]

fn caps_parse_rejects_unknown_token() {
    let err = parse_caps(Some("spec,re-plan")).unwrap_err();

    assert!(err.contains("re-plan"), "{}", err);

    // A typo must not silently degrade to a partial grant.

    assert!(parse_caps(Some("replan,bogus")).is_err());
}

#[test]

fn caps_replan_commands_are_gated() {
    let default = parse_caps(None).unwrap();

    let replan_cmds = vec![
        Commands::AddDependency {
            feature: "a".into(),

            depends_on: "b".into(),
        },
        Commands::RemoveDependency {
            feature: "a".into(),

            depends_on: "b".into(),
        },
        Commands::SetParallelSafe {
            id: "a".into(),

            safe: true,
        },
        Commands::SetParallelGroup {
            id: "a".into(),

            group: None,
        },
        Commands::GroupRemoveFeature {
            group_id: "g".into(),

            feature_id: "a".into(),
        },
        Commands::GroupRemoveChild {
            parent_id: "g".into(),

            child_id: "h".into(),
        },
        Commands::SetGroupDepends {
            group_id: "g".into(),

            depends_on: "h".into(),
        },
        Commands::RemoveGroupDepends {
            group_id: "g".into(),

            depends_on: "h".into(),
        },
        Commands::SetGroupParallel {
            group_id: "g".into(),

            parallel: true,
        },
        Commands::SetGroupScoutFeature {
            group_id: "g".into(),

            feature_id: None,
        },
        Commands::AddParallelGroup {
            group_id: "g".into(),

            group_name: "p".into(),

            feature_ids: vec![],
        },
        Commands::RemoveParallelGroup {
            group_id: "g".into(),

            group_name: "p".into(),
        },
        Commands::Bump { id: "a".into() },
        Commands::BumpNow { id: "a".into() },
        Commands::ClearBumpNow { id: "a".into() },
        Commands::SetPriorityRank {
            id: "a".into(),
            rank: -1,
        },
        Commands::AddBarrier {
            id: "m".into(),
            name: "M".into(),
            from_group: None,
            prerequisite: vec!["a".into()],
        },
        Commands::SetFeatureBarrier {
            feature: "a".into(),
            barrier: "m".into(),
        },
        Commands::RemoveFeatureBarrier {
            feature: "a".into(),
            barrier: "m".into(),
        },
        Commands::AdhocIntegrate {
            id: "a".into(),

            group: "g".into(),
        },
    ];

    for cmd in &replan_cmds {
        assert_eq!(
            required_capability(cmd),
            Some(Capability::Replan),
            "{:?} should require replan",
            cmd
        );

        assert!(
            check_capability(cmd, &default, None).is_err(),
            "{:?} should be refused by default",
            cmd
        );

        assert!(
            check_capability(cmd, ALL_CAPS, None).is_ok(),
            "{:?} should pass with all caps",
            cmd
        );
    }
}

/// `flowd-gate-authority`: `check_capability` never grants the `gate`
/// family, whatever `granted` holds — including `&[Capability::Gate]`
/// itself, a value `parse_caps` can no longer even produce (`gate` is a
/// retired, rejected token), but which this defeat-provable check still
/// refuses if handed in directly. Gate authority comes only from flowd's own
/// `/etc/flowd/policy.yaml` now; the real CLI dispatch path
/// (`src/fragments/runtime.rs`'s `run`/`run_shell`) never calls this
/// function for a gate-family command at all, routing to `crate::gate`'s
/// flowd round trip instead — this test is about the function's own
/// behaviour as a description of the boundary, not about how dispatch
/// reaches it.
#[test]

fn caps_gate_commands_are_never_granted_by_forgectl_caps() {
    let default = parse_caps(None).unwrap();

    let gate_cmds = vec![
        Commands::SetCi {
            id: "a".into(),

            green: Some(true),

            collected: None,

            executed: None,
        },
        Commands::SetReview {
            id: "a".into(),
            verdict: GateVerdict::Pass,
            verdict_file: None,
            sha: None,
        },
        Commands::MergeFeature {
            id: "a".into(),

            no_push: false,
        },
        Commands::AdoptMerged {
            id: "a".into(),
            commit: "c28b560".into(),
            ci_exit: None,
            replace: None,
        },
        Commands::SetDefaultBranch {
            branch: "trunkish".into(),
        },
        Commands::Import {
            path: Some(PathBuf::from("backup.json")),

            force: true,
        },
    ];

    for cmd in &gate_cmds {
        assert_eq!(
            required_capability(cmd),
            Some(Capability::Gate),
            "{:?} should require gate",
            cmd
        );

        assert!(
            check_capability(cmd, &default, None).is_err(),
            "{:?} should be refused by default",
            cmd
        );

        // `&[Capability::Gate]` is not a value `parse_caps` can produce any
        // more (see `caps_gate_token_is_retired_not_merely_unknown` below),
        // but even handed in directly it must still refuse: nothing in
        // `granted` can ever satisfy the gate family.
        assert!(
            check_capability(cmd, &[Capability::Gate], None).is_err(),
            "{:?} must refuse even when the caller holds Capability::Gate directly",
            cmd
        );

        assert!(
            check_capability(cmd, ALL_CAPS, None).is_err(),
            "{:?} must refuse under FORGECTL_CAPS=all — 'all' no longer includes gate",
            cmd
        );

        // Holding every other family is not holding this one either.

        for other in [Capability::Spec, Capability::Plan, Capability::Replan] {
            assert!(
                check_capability(cmd, &[other], None).is_err(),
                "{:?} should still be refused holding only {}",
                cmd,
                other.as_str()
            );
        }

        // The refusal for a gate-family command names flowd's own policy
        // file, not the old `FORGECTL_CAPS=` etiquette (`daemon.md` section
        // 10). It names the file beside `--config`, never a fixed root path.
        let msg = check_capability(cmd, ALL_CAPS, None).unwrap_err();
        assert!(
            msg.contains("policy.yaml beside flowd's --config") && !msg.contains("/etc/flowd"),
            "{:?}'s refusal must name flowd's policy file: {}",
            cmd,
            msg
        );
        assert!(
            !msg.contains("FORGECTL_CAPS="),
            "{:?}'s refusal must not suggest granting via FORGECTL_CAPS=: {}",
            cmd,
            msg
        );
    }
}

/// AC10/daemon.md section 10: `FORGECTL_CAPS=gate` is a retired, rejected
/// token — exit 2, naming the change — not folded into the generic "unknown
/// capability" list the way a typo like `re-plan` is. `all` no longer grants
/// `gate` either.
#[test]

fn caps_gate_token_is_retired_not_merely_unknown() {
    let err = parse_caps(Some("gate")).unwrap_err();

    assert!(err.contains("no longer recognizes 'gate'"), "{}", err);

    assert!(err.contains("flowd"), "{}", err);

    assert!(parse_caps(Some("spec,gate")).is_err());

    assert_eq!(parse_caps(Some("all")).unwrap(), ALL_CAPS.to_vec());

    assert!(
        !ALL_CAPS.contains(&Capability::Gate),
        "FORGECTL_CAPS=all must never grant gate"
    );
}

/// `flowd-messages-name-loaded-config`: the gate hints name the policy file
/// beside the daemon's `--config`, never a fixed root `etc` path, because a
/// user-mode flowd loads a file somewhere else.
#[test]
fn gate_hints_never_name_a_fixed_root_policy_path() {
    let footer = capability_footer_lines(&parse_caps(None).unwrap(), None).join("\n");
    let retired = parse_caps(Some("gate")).unwrap_err();

    for text in [&footer, &retired] {
        assert!(!text.contains("/etc/flowd"), "{}", text);
        assert!(text.contains("policy.yaml beside"), "{}", text);
        assert!(text.contains("flowd --help"), "{}", text);
    }
}

#[test]

fn caps_import_force_matches_bump_now_in_the_read_only_posture() {
    let read_only: Vec<Capability> = Vec::new();

    let import = Commands::Import {
        path: Some(PathBuf::from("backup.json")),

        force: true,
    };

    let bump_now = Commands::BumpNow { id: "a".into() };

    assert!(
        check_capability(&import, &read_only, None).is_err(),
        "import --force must be refused under FORGECTL_CAPS=''"
    );

    assert!(
        check_capability(&bump_now, &read_only, None).is_err(),
        "bump-now must be refused under FORGECTL_CAPS=''"
    );
}

#[test]

fn caps_plan_and_spec_commands_pass_by_default() {
    let default = parse_caps(None).unwrap();

    let cmds = vec![
        Commands::AddGroup {
            id: "g".into(),

            name: "G".into(),

            goal: "goal".into(),

            completion: "all".into(),

            n_of_m: None,
        },
        Commands::GroupAddFeature {
            group_id: "g".into(),

            feature_id: "a".into(),
        },
        Commands::GroupAddChild {
            parent_id: "g".into(),

            child_id: "h".into(),
        },
        Commands::AdhocStart {
            id: "a".into(),

            branch: "feature/a".into(),
        },
        Commands::SetCriteria {
            id: "a".into(),

            criteria: vec!["c".into()],
        },
        Commands::SetTestPlan {
            id: "a".into(),

            steps: vec!["t".into()],
        },
        Commands::SetRisk {
            id: "a".into(),

            risk: 3,
        },
        Commands::SetHandoff {
            id: "a".into(),

            handoff: "h".into(),
        },
        Commands::SetProblem {
            id: "a".into(),

            problem: "p".into(),
        },
        Commands::AddChecklistGroup {
            feature_id: "a".into(),

            group_id: "g".into(),

            title: "Ship".into(),

            ordering: ChecklistOrdering::Unordered,
        },
        Commands::AddChecklistItem {
            feature_id: "a".into(),

            group_id: "g".into(),

            item_id: "i".into(),

            text: "do it".into(),
        },
    ];

    for cmd in &cmds {
        let required = required_capability(cmd).expect("every command listed here is a gated one");

        assert!(
            check_capability(cmd, &default, None).is_ok(),
            "{:?} refused",
            cmd
        );

        assert!(
            check_capability(cmd, &[], None).is_err(),
            "{:?} should be refused in the read-only posture",
            cmd
        );

        // Holding *a* capability is not holding *this* one: a caller who

        // was granted `plan` must still be refused a spec edit, and the

        // refusal has to name both the command and the capability it

        // wants or there is nothing for the operator to act on. Checked

        // for every gated command, since none of this is a property of

        // whichever command was added most recently.

        for other in ALL_CAPS.iter().filter(|c| **c != required) {
            let refused = match check_capability(cmd, std::slice::from_ref(other), None) {
                Err(why) => why,

                Ok(()) => panic!("{:?} passed while holding only {}", cmd, other.as_str()),
            };

            assert!(
                refused.contains(&command_name(cmd)),
                "the refusal does not name the command: {}",
                refused
            );

            assert!(
                refused.contains(required.as_str()),
                "the refusal does not name the capability: {}",
                refused
            );
        }
    }
}

#[test]

fn caps_queries_and_reality_recording_are_ungated() {
    // Read-only queries and "what git/CI actually did" are never gated:

    // they describe reality rather than reshaping the plan.

    let ungated = vec![
        Commands::ShowReady,
        Commands::StatusSummary,
        Commands::ShowFeature { id: "a".into() },
        Commands::SelectNext {
            allow_dirty: false,

            claim: false,

            allow_stale_release: false,
        },
        Commands::CheckClean,
        Commands::SyncAll { id: "a".into() },
        Commands::SetBranch {
            id: "a".into(),

            sha: "abc".into(),
        },
        Commands::CheckMergeReady { id: "a".into() },
        Commands::IdleWork,
        // Reading this node's own CI logs, and applying the operator's own

        // retention policy to them, are both facts about this machine's

        // disk rather than edits to the plan.
        Commands::Ci {
            command: CiCommands::Grep {
                pattern: "panicked".into(),

                json: false,
            },
        },
        Commands::Ci {
            command: CiCommands::Prune {
                dry_run: true,
                idle_secs: None,
            },
        },
        // Recording an agent's own checklist progress, not reshaping the
        // plan — see src/fragments/capabilities.rs's comment on the family.
        Commands::CompleteChecklistItem {
            feature_id: "a".into(),

            group_id: "g".into(),

            item_id: "i".into(),

            evidence: None,
        },
        Commands::ReopenChecklistItem {
            feature_id: "a".into(),

            group_id: "g".into(),

            item_id: "i".into(),
        },
        Commands::SetChecklistEvidence {
            feature_id: "a".into(),

            group_id: "g".into(),

            item_id: "i".into(),

            evidence: "PR #1".into(),
        },
        Commands::ShowChecklist { id: "a".into() },
    ];

    for cmd in &ungated {
        assert_eq!(
            required_capability(cmd),
            None,
            "{:?} should be ungated",
            cmd
        );

        assert!(
            check_capability(cmd, &[], None).is_ok(),
            "{:?} refused",
            cmd
        );
    }
}

#[test]

fn caps_refusal_message_names_command_agent_and_fix() {
    let cmd = Commands::AddDependency {
        feature: "f12".into(),

        depends_on: "f7".into(),
    };

    let msg = check_capability(&cmd, &parse_caps(None).unwrap(), Some("implementer")).unwrap_err();

    assert!(msg.contains("'add-dependency'"), "{}", msg);

    assert!(msg.contains("'replan'"), "{}", msg);

    assert!(msg.contains("implementer"), "{}", msg);

    assert!(msg.contains("granted: spec, plan"), "{}", msg);

    // The suggested grant preserves what the caller already holds.

    assert!(msg.contains("FORGECTL_CAPS=spec,plan,replan"), "{}", msg);
}

#[test]

fn caps_refusal_message_names_the_caller_without_naming_a_layer() {
    let cmd = Commands::BumpNow { id: "a".into() };

    let msg = check_capability(&cmd, &[], None).unwrap_err();

    assert!(msg.contains("supplied no identity"), "{}", msg);

    assert!(msg.contains("granted: none"), "{}", msg);

    let node = "b8b7cb0f2f8a4a1e9c5d3f7a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4";

    let named = check_capability(&cmd, &[], Some(&format!("{node}/worker-1"))).unwrap_err();

    assert!(
        named.contains(&format!("agent '{node}/worker-1'")),
        "{}",
        named
    );

    assert!(
        !named.contains("$FORGECTL_AGENT"),
        "the refusal must not claim a layer it cannot see: {}",
        named
    );
}

#[test]

fn no_capability_summary_names_a_command() {
    use clap::CommandFactory;

    let cli = Cli::command();

    let commands: std::collections::BTreeSet<String> = cli
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();

    for cap in EVERY_FAMILY {
        for word in cap.summary().split_whitespace() {
            let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');

            assert!(
                !commands.contains(word),
                "the {} summary names the command `{}`: {:?}",
                cap.as_str(),
                word,
                cap.summary(),
            );
        }
    }
}

#[test]

fn the_plan_footer_files_each_command_under_the_family_the_gate_enforces() {
    let printed = footer_families();

    for cmd in every_gated_command() {
        let name = command_name(&cmd);

        let filed = printed
            .get(&name)
            .unwrap_or_else(|| panic!("show-plan's footer never names {}", name));

        assert_eq!(
            Some(*filed),
            required_capability(&cmd),
            "the footer files {} under {} while the gate requires {:?}",
            name,
            filed.as_str(),
            required_capability(&cmd).map(Capability::as_str),
        );
    }

    assert_eq!(
        printed.len(),
        every_gated_command().len(),
        "the footer prints {} commands and this sweep knows {}: {:?}",
        printed.len(),
        every_gated_command().len(),
        printed.keys().collect::<Vec<_>>(),
    );
}

#[test]

fn grouping_is_granted_by_default_and_bump_now_is_not_on_every_surface() {
    let default = parse_caps(None).unwrap();

    let group = Commands::GroupAddFeature {
        group_id: "e1-foundations".into(),

        feature_id: "capability-footer-contradicts-itself".into(),
    };

    let bump = Commands::BumpNow {
        id: "capability-footer-contradicts-itself".into(),
    };

    // The gate.

    assert!(
        check_capability(&group, &default, None).is_ok(),
        "group-add-feature is refused under the default grant"
    );

    let refused = check_capability(&bump, &default, None)
        .expect_err("bump-now must be refused under the default grant");

    assert!(refused.contains("'replan'"), "{}", refused);

    // What `show-capabilities` prints.

    assert!(Capability::Plan
        .commands()
        .iter()
        .any(|c| c == "group-add-feature"));

    assert!(Capability::Replan
        .commands()
        .iter()
        .any(|c| c == "bump-now"));

    // What `show-plan`'s footer prints, including which side of the

    // grant it puts each family on for a caller holding the default.

    let printed = footer_families();

    assert_eq!(printed.get("group-add-feature"), Some(&Capability::Plan));

    assert_eq!(printed.get("bump-now"), Some(&Capability::Replan));

    let lines = capability_footer_lines(&default, None);

    assert!(
        footer_heading(&lines, Capability::Plan).contains("[yes]"),
        "{}",
        footer_heading(&lines, Capability::Plan)
    );

    assert!(
        footer_heading(&lines, Capability::Replan).contains("[NO ]"),
        "{}",
        footer_heading(&lines, Capability::Replan)
    );
}

#[test]

fn the_footer_marks_families_by_the_callers_grant_not_by_the_default() {
    // `plan` is in the default grant, so a block computed from the default

    // cannot distinguish itself from one computed from this caller.

    assert!(DEFAULT_CAPS.contains(&Capability::Plan));

    let spec_only = capability_footer_lines(&[Capability::Spec], Some("spec"));

    assert!(
        footer_heading(&spec_only, Capability::Spec).contains("[yes]"),
        "{}",
        footer_heading(&spec_only, Capability::Spec)
    );

    assert!(
        footer_heading(&spec_only, Capability::Plan).contains("[NO ]"),
        "under FORGECTL_CAPS=spec the footer still calls plan granted: {}",
        footer_heading(&spec_only, Capability::Plan)
    );

    assert!(
        spec_only[0].contains("FORGECTL_CAPS: spec"),
        "the footer does not say how the grant was read: {}",
        spec_only[0]
    );

    assert!(
        spec_only.iter().any(|l| l.contains("self-granting")),
        "a caller missing a family is not told what to do about it"
    );

    let all = capability_footer_lines(ALL_CAPS, Some("all"));

    for cap in ALL_CAPS {
        assert!(
            footer_heading(&all, *cap).contains("[yes]"),
            "{}",
            footer_heading(&all, *cap)
        );
    }

    assert!(
        !all.iter().any(|l| l.contains("self-granting")),
        "a caller holding everything is warned about refusals it cannot hit"
    );

    let empty = capability_footer_lines(&[], Some(""));

    for cap in ALL_CAPS {
        assert!(
            footer_heading(&empty, *cap).contains("[NO ]"),
            "{}",
            footer_heading(&empty, *cap)
        );
    }

    assert!(empty[0].contains("set but empty"), "{}", empty[0]);

    let default = capability_footer_lines(DEFAULT_CAPS, None);

    assert!(
        default[0].contains("unset (default grant)"),
        "{}",
        default[0]
    );
}

#[test]

fn every_command_the_footer_prints_is_a_subcommand_clap_accepts() {
    use clap::CommandFactory;

    let cli = Cli::command();

    let accepted: std::collections::BTreeSet<String> = cli
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();

    let printed = footer_families();

    assert!(!printed.is_empty(), "the footer named no commands at all");

    for name in printed.keys() {
        assert!(
            accepted.contains(name),
            "the footer prints `{}`, which clap does not accept as a subcommand",
            name
        );
    }
}
