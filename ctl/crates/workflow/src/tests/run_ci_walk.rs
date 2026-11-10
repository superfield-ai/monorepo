// `run-ci`'s v1 command walk on the one engine (design step 13): the commands
// are the run steps of one chain, issued by the forge-flow driver through a run
// port. `include!`d into `mod tests`.

mod run_ci_walk {
    use crate::command_walk::{walk_commands, V1Commands};
    use forge_flow::{PortCall, PortReply, RunPort};

    fn commands(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("cmd-{i}")).collect()
    }

    /// Records each command the driver issues, and fails the ones named.
    struct Recording {
        calls: Vec<String>,
        fail: Vec<&'static str>,
    }

    impl RunPort for Recording {
        fn run(&mut self, call: &PortCall<'_>) -> PortReply {
            let command = call.step.run[0].clone();
            let failed = self.fail.contains(&command.as_str());
            self.calls.push(command.clone());
            if failed {
                PortReply::Failed {
                    reason: format!("{command} failed"),
                }
            } else {
                PortReply::Finished {
                    reply: String::new(),
                    spend: Default::default(),
                    node: None,
                }
            }
        }
    }

    #[test]
    fn the_port_is_called_once_per_command_in_order() {
        let mut port = Recording {
            calls: Vec::new(),
            fail: Vec::new(),
        };
        walk_commands(&commands(3), true, &mut port).unwrap();
        assert_eq!(port.calls, ["cmd-0", "cmd-1", "cmd-2"]);
    }

    #[test]
    fn two_equal_commands_are_still_two_calls() {
        let mut port = Recording {
            calls: Vec::new(),
            fail: Vec::new(),
        };
        let twice = vec!["same".to_string(), "same".to_string()];
        walk_commands(&twice, true, &mut port).unwrap();
        assert_eq!(port.calls, ["same", "same"]);
    }

    #[test]
    fn the_walk_stops_at_the_first_failure() {
        let mut port = Recording {
            calls: Vec::new(),
            fail: vec!["cmd-1"],
        };
        walk_commands(&commands(4), true, &mut port).unwrap();
        assert_eq!(port.calls, ["cmd-0", "cmd-1"], "cmd-2 and cmd-3 never run");
    }

    #[test]
    fn a_walk_that_is_not_fail_fast_runs_every_command() {
        let mut port = Recording {
            calls: Vec::new(),
            fail: vec!["cmd-1"],
        };
        walk_commands(&commands(4), false, &mut port).unwrap();
        assert_eq!(port.calls, ["cmd-0", "cmd-1", "cmd-2", "cmd-3"]);
    }

    fn ci_result(green: bool, tag: &str) -> forge_ci::CiResult {
        forge_ci::CiResult {
            green,
            stdout: format!("out-{tag}\n"),
            stderr: format!("err-{tag}\n"),
            tests_collected: 2,
            tests_executed: 1,
            skipped: Vec::new(),
            package_selection: None,
            per_check: Vec::new(),
            cost: Default::default(),
            exit_code: Some(if green { 0 } else { 1 }),
            interrupted: false,
            infrastructure_class: None,
        }
    }

    fn empty_ci() -> forge_ci::CiResult {
        let mut ci = ci_result(true, "");
        ci.stdout.clear();
        ci.stderr.clear();
        ci.tests_collected = 0;
        ci.tests_executed = 0;
        ci.exit_code = None;
        ci
    }

    /// The loop the walk replaced, kept here as the reference it must equal.
    fn the_old_loop(
        commands: &[String],
        scoped: bool,
        run_one: &mut dyn FnMut(&str) -> forge_ci::CiResult,
    ) -> forge_ci::CiResult {
        let mut ci = empty_ci();
        for command in commands {
            let one = run_one(command);
            if scoped {
                ci.stdout.push_str(&format!("== {} ==\n", command));
            }
            let green = one.green;
            crate::absorb_command_result(&mut ci, one);
            if !green {
                break;
            }
        }
        ci
    }

    fn walked(
        commands: &[String],
        scoped: bool,
        run_one: &mut dyn FnMut(&str) -> forge_ci::CiResult,
    ) -> forge_ci::CiResult {
        let mut ci = empty_ci();
        let mut port = V1Commands {
            ci: &mut ci,
            scoped,
            run_one,
        };
        walk_commands(commands, true, &mut port).unwrap();
        ci
    }

    #[test]
    fn the_run_result_equals_the_one_the_old_loop_made() {
        for (scoped, fail_at) in [(false, None), (true, None), (false, Some(1)), (true, Some(0))] {
            let cmds = commands(3);
            let mut calls_new = Vec::new();
            let mut calls_old = Vec::new();
            let pick = |command: &str, fail_at: Option<usize>| {
                let at: usize = command.trim_start_matches("cmd-").parse().unwrap();
                ci_result(Some(at) != fail_at, command)
            };
            let new = walked(&cmds, scoped, &mut |c| {
                calls_new.push(c.to_string());
                pick(c, fail_at)
            });
            let old = the_old_loop(&cmds, scoped, &mut |c| {
                calls_old.push(c.to_string());
                pick(c, fail_at)
            });
            assert_eq!(calls_new, calls_old, "scoped {scoped} fail {fail_at:?}");
            assert_eq!(
                format!("{new:?}"),
                format!("{old:?}"),
                "scoped {scoped} fail {fail_at:?}"
            );
        }
    }

    #[test]
    fn a_red_command_leaves_the_run_red_with_its_exit_status() {
        let ci = walked(&commands(3), false, &mut |c| ci_result(c != "cmd-1", c));
        assert!(!ci.green);
        assert_eq!(ci.exit_code, Some(1));
        assert!(ci.stdout.contains("out-cmd-1") && !ci.stdout.contains("out-cmd-2"));
    }
}
