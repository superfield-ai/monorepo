    use super::*;
    use crate::parking_store::{ParkReason, ParkingStore, RetryPolicy};
    use forge_core::{PromptDelivery, VendorOutput};

    fn scratch_db_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("workctl-vendor-policy-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("plan")
    }

    /// A fake vendor scripted in `sh`. `script` runs with the prompt on stdin
    /// and its stdout read as text, or as JSON `result` when `json` is set.
    fn sh_vendor(db: &mut Database, id: &str, script: &str, json: bool) {
        let output = if json {
            VendorOutput::JsonField("result".to_string())
        } else {
            VendorOutput::Text
        };
        db.vendor_register(
            id,
            "sh",
            vec!["-c".to_string(), script.to_string()],
            PromptDelivery::Stdin,
            output,
            if json { Some("is_error".to_string()) } else { None },
        )
        .unwrap();
    }

    fn request(exec_id: &str, step: &str, visit: u32, prompt: &str) -> FailoverRequest {
        FailoverRequest {
            exec_id: exec_id.to_string(),
            step_id: step.to_string(),
            step_number: visit,
            prompt: prompt.to_string(),
            required_capabilities: Vec::new(),
        }
    }

    fn opts(timeout_secs: u64) -> forge_agent::InvokeOptions {
        forge_agent::InvokeOptions::with_timeout(Duration::from_secs(timeout_secs))
    }

    /// A counter file the fake "side-effect" vendor bumps on every call, so
    /// the tests can see how many times an action really ran.
    fn counting_vendor(db: &mut Database, id: &str, counter: &Path, reply: &str) {
        let script = format!(
            "echo x >> {}; echo '{}'",
            counter.display(),
            reply
        );
        sh_vendor(db, id, &script, false);
    }

    fn count(counter: &Path) -> usize {
        std::fs::read_to_string(counter).map(|s| s.lines().count()).unwrap_or(0)
    }

    // --- Stores ---

    #[test]
    fn invocation_records_round_trip_and_recover_by_key() {
        let db_path = scratch_db_path("records");
        let store = InvocationStore::at(&db_path);
        let req = request("exec-1", "plan", 1, "hello");
        let mut rec = StoredInvocation {
            key: req.key(),
            invocation_id: format!("{}-1", req.key()),
            exec_id: "exec-1".to_string(),
            step_id: "plan".to_string(),
            step_number: 1,
            vendor_id: "a".to_string(),
            model: Some("m".to_string()),
            attempt: 1,
            input_digest: req.input_digest(),
            status: "started".to_string(),
            output: None,
            cost_usd: 0.0,
            tokens: 0,
            side_effects: Vec::new(),
            detail: None,
            started_at: 10,
            finished_at: None,
        };
        store.put(&rec).unwrap();
        assert_eq!(store.completed_for_key(&req.key()).unwrap(), None, "started is not completed");

        rec.status = "completed".to_string();
        rec.output = Some("the reply".to_string());
        rec.finished_at = Some(11);
        store.put(&rec).unwrap();
        let read = InvocationStore::at(&db_path).completed_for_key(&req.key()).unwrap().expect("completed");
        assert_eq!(read, rec);
        assert_eq!(read.to_record().status, InvocationStatus::Completed);
        assert_eq!(StoredInvocation::from_record(&read.to_record()), read);

        assert!(store
            .attach_side_effect(
                &rec.invocation_id,
                StoredSideEffect {
                    kind: "push".to_string(),
                    reference: "abc".to_string(),
                    completed: true,
                },
            )
            .unwrap());
        assert_eq!(store.for_exec("exec-1").unwrap()[0].side_effects.len(), 1);
        assert!(!store.attach_side_effect("nope", StoredSideEffect { kind: String::new(), reference: String::new(), completed: true }).unwrap());
    }

    #[test]
    fn the_breaker_store_round_trips_every_field() {
        let db_path = scratch_db_path("breaker");
        let store = BreakerStore::at(&db_path);
        let mut breaker = CircuitBreaker::default();
        let policy = forge_agent::breaker::BreakerPolicy {
            failover_after: 1,
            ..Default::default()
        };
        breaker.record_failure("a", FailureClass::RateLimit, 100, &policy);
        breaker.record_success("b", 1.5);
        store.save(&breaker).unwrap();
        let read = BreakerStore::at(&db_path).load().unwrap();
        assert_eq!(read, breaker);
        assert_eq!(read.state("a").last_failure, Some(FailureClass::RateLimit));

        // Merging one vendor keeps the other's state.
        let mut other = CircuitBreaker::default();
        other.record_success("c", 0.1);
        store.merge_vendor("c", &other).unwrap();
        let merged = store.load().unwrap();
        assert!(merged.is_open("a", 100));
        assert!((merged.spent_usd("c") - 0.1).abs() < 1e-9);
    }

    // --- `ctl-vendor-breaker-operator-controls`: the operator's two commands ---

    /// An open breaker and a healthy one in the same store, as a vendor
    /// outage leaves it.
    fn breaker_with_one_open(db_path: &Path, now: u64) -> CircuitBreaker {
        let policy = forge_agent::breaker::BreakerPolicy {
            failover_after: 1,
            open_secs: 3_600,
            open_cap_secs: 3_600,
            ..Default::default()
        };
        let mut breaker = CircuitBreaker::default();
        breaker.record_failure("claude", FailureClass::Transport, now, &policy);
        breaker.record_success("codex", 1.25);
        BreakerStore::at(db_path).save(&breaker).unwrap();
        breaker
    }

    #[test]
    fn resetting_one_vendors_breaker_leaves_every_other_vendor_alone() {
        let db_path = scratch_db_path("breaker-reset");
        let now = crate::now_secs();
        breaker_with_one_open(&db_path, now);
        let store = BreakerStore::at(&db_path);
        assert!(store.load().unwrap().is_open("claude", now));

        let was = store.reset("claude").unwrap().expect("claude had state");
        assert!(was.open_until > now, "the reset reports the state it cleared: {was:?}");
        assert_eq!(was.last_failure.as_deref(), Some("transport"));

        let after = BreakerStore::at(&db_path).load().unwrap();
        assert!(!after.is_open("claude", now), "the breaker an operator reset must be closed");
        assert_eq!(after.state("claude"), BreakerState::default(), "reset means as if never called");
        assert!((after.spent_usd("codex") - 1.25).abs() < 1e-9, "another vendor's spend is untouched");

        // Idempotent: a second reset has nothing to clear and says so rather
        // than inventing an entry.
        assert_eq!(store.reset("claude").unwrap(), None);
    }

    /// The report an operator reads instead of the sidecar JSON. Both states
    /// in one table, each number named, and the file's own path on it.
    #[test]
    fn breaker_show_renders_the_open_vendor_its_reopen_time_and_the_store_path() {
        let db_path = scratch_db_path("breaker-render");
        let now = crate::now_secs();
        let breaker = breaker_with_one_open(&db_path, now);
        let store = BreakerStore::at(&db_path);
        let views = breaker_views(&breaker, now);
        assert_eq!(
            views.iter().map(|v| v.vendor_id.as_str()).collect::<Vec<_>>(),
            vec!["claude", "codex"],
            "sorted, so two runs of `show` read the same"
        );
        let open = views.iter().find(|v| v.vendor_id == "claude").unwrap();
        assert!(open.open && open.open_until > now);
        assert_eq!(open.last_failure.as_deref(), Some("transport"));
        assert!(!views.iter().find(|v| v.vendor_id == "codex").unwrap().open);

        let text = render_breakers(&views, now, store.data_path());
        assert!(text.contains(&store.data_path().display().to_string()), "{text}");
        assert!(text.contains("claude") && text.contains("open"), "{text}");
        assert!(text.contains("codex") && text.contains("closed"), "{text}");
        assert!(text.contains("transport"), "the failure class that opened it: {text}");
        assert!(text.contains("1.2500"), "the spend an operator checks a ceiling against: {text}");
        assert!(text.contains("workctl vendor breaker reset"), "the way out is on the page: {text}");

        // A vendor with nothing recorded is an answer, not a refusal.
        let closed = render_breakers(&[closed_view("fresh")], now, store.data_path());
        assert!(closed.contains("fresh") && closed.contains("closed"), "{closed}");
        assert!(render_breakers(&[], now, store.data_path()).contains("nothing recorded"));
    }

    /// The commands themselves, through `execute_command`: the exit code is
    /// the whole report for a caller, and `show` on an id that is not a
    /// vendor must refuse rather than invent a closed breaker for it.
    #[test]
    fn the_breaker_commands_answer_show_and_reset_through_the_cli_layer() {
        let db_path = scratch_db_path("breaker-cli");
        let now = crate::now_secs();
        let mut db = Database::new();
        sh_vendor(&mut db, "claude", "echo hi", false);
        sh_vendor(&mut db, "codex", "echo hi", false);
        db.save(&db_path).unwrap();
        breaker_with_one_open(&db_path, now);

        let show = |db: &mut Database, id: Option<&str>| {
            crate::execute_command(
                db,
                &db_path,
                crate::Commands::Vendor {
                    command: crate::VendorCommands::Breaker {
                        command: crate::BreakerCommands::Show {
                            id: id.map(str::to_string),
                        },
                    },
                },
            )
        };
        assert_eq!(show(&mut db, None).exit_code(), 0, "show answers for every vendor");
        assert_eq!(show(&mut db, Some("claude")).exit_code(), 0, "and for one");
        assert_eq!(
            show(&mut db, Some("codex")).exit_code(),
            0,
            "a vendor with nothing recorded is answered, not refused"
        );
        assert_eq!(
            show(&mut db, Some("ghost")).exit_code(),
            forge_core::exit::EXIT_REFUSED,
            "an id that is not a vendor is refused by name"
        );
        assert!(!show(&mut db, None).is_dirty(), "reading a sidecar never dirties the plan");

        let reset = |db: &mut Database, id: &str| {
            crate::execute_command(
                db,
                &db_path,
                crate::Commands::Vendor {
                    command: crate::VendorCommands::Breaker {
                        command: crate::BreakerCommands::Reset { id: id.to_string() },
                    },
                },
            )
        };
        assert_eq!(
            reset(&mut db, "ghost").exit_code(),
            forge_core::exit::EXIT_REFUSED,
            "nothing to reset and no such vendor: refused"
        );
        let outcome = reset(&mut db, "claude");
        assert_eq!(outcome.exit_code(), 0);
        assert!(!outcome.is_dirty(), "the breaker is a sidecar, not the plan");
        assert!(!BreakerStore::at(&db_path).load().unwrap().is_open("claude", now));
        assert_eq!(reset(&mut db, "claude").exit_code(), 0, "already closed is not a failure");
    }

    /// Criterion 4, at the command layer: a breaker file that cannot be
    /// parsed is an engineering error naming the file, never an empty
    /// breaker that reads as "every vendor is fine".
    #[test]
    fn an_unreadable_breaker_file_is_an_engineering_error_not_an_empty_breaker() {
        let db_path = scratch_db_path("breaker-corrupt");
        let mut db = Database::new();
        sh_vendor(&mut db, "claude", "echo hi", false);
        db.save(&db_path).unwrap();
        let store = BreakerStore::at(&db_path);
        std::fs::write(store.data_path(), "{ this is not the store schema").unwrap();

        let err = store.load().unwrap_err();
        assert!(err.contains(&store.data_path().display().to_string()), "the error names the file: {err}");
        assert!(store.reset("claude").unwrap_err().contains("vendor-breaker.json"));
        assert_eq!(
            crate::execute_command(
                &mut db,
                &db_path,
                crate::Commands::Vendor {
                    command: crate::VendorCommands::Breaker {
                        command: crate::BreakerCommands::Show { id: None },
                    },
                },
            )
            .exit_code(),
            forge_core::exit::EXIT_FAILED,
        );
        // And nothing in the policy layer answers "exhausted" from a file it
        // could not read: `policy_exhausted_until` is what the loop pauses
        // on, and a pause on garbage would hide the fault.
        assert_eq!(policy_exhausted_until(&db_path, "claude", crate::now_secs()), None);
    }

    // --- Policy resolution ---

    #[test]
    fn a_policy_naming_an_unregistered_vendor_is_refused_by_name() {
        let mut db = Database::new();
        sh_vendor(&mut db, "a", "echo a", false);
        assert!(resolve_policy(&db, "a").is_ok());
        let err = resolve_policy(&db, "a,ghost").unwrap_err();
        assert!(err.contains("vendor not found: ghost"), "{err}");
        assert!(resolve_policy(&db, "a:bogus=1").unwrap_err().contains("invalid vendor policy"));
    }

    // --- The real path, with sh-scripted fakes ---

    #[test]
    fn rate_limit_and_outage_fail_over_in_policy_order_and_leave_records() {
        let db_path = scratch_db_path("order");
        let mut db = Database::new();
        sh_vendor(&mut db, "limited", "echo '429 rate limit exceeded' >&2; exit 1", false);
        sh_vendor(&mut db, "down", "echo '503 service unavailable' >&2; exit 1", false);
        sh_vendor(&mut db, "healthy", "echo answered", false);
        let resolved = resolve_policy(&db, "!failover-after=1;backoff=0,limited,down,healthy").unwrap();
        let req = request("exec-1", "plan", 1, "do it");
        let out = invoke_step(&db_path, &resolved, &opts(10), &req);
        let StepCall::Reply { reply, vendor_id, recovered, .. } = out else {
            panic!("{out:?}");
        };
        assert_eq!(reply, "answered");
        assert_eq!(vendor_id, "healthy");
        assert!(!recovered);

        let records = InvocationStore::at(&db_path).for_exec("exec-1").unwrap();
        let order: Vec<(&str, &str)> = records.iter().map(|r| (r.vendor_id.as_str(), r.status.as_str())).collect();
        assert_eq!(
            order,
            vec![("limited", "rate-limit"), ("down", "outage"), ("healthy", "completed")]
        );
        assert!(records.iter().all(|r| r.input_digest == req.input_digest()));
        let breaker = BreakerStore::at(&db_path).load().unwrap();
        let now = crate::now_secs();
        assert!(breaker.is_open("limited", now));
        assert!(breaker.is_open("down", now));
        assert!(!breaker.is_open("healthy", now));
    }

    #[test]
    fn a_malformed_reply_is_retried_once_on_the_same_vendor_then_fails_over() {
        let db_path = scratch_db_path("malformed");
        let counter = db_path.with_extension("count");
        let mut db = Database::new();
        sh_vendor(
            &mut db,
            "garbled",
            &format!("echo x >> {}; echo 'not json at all'", counter.display()),
            true,
        );
        sh_vendor(&mut db, "fallback", "echo '{\"result\": \"fine\"}'", true);
        let resolved = resolve_policy(&db, "garbled:retries=2,fallback").unwrap();
        let mut req = request("exec-2", "plan", 1, "json please");
        req.required_capabilities = vec!["json".to_string()];
        let out = invoke_step(&db_path, &resolved, &opts(10), &req);
        assert!(matches!(out, StepCall::Reply { ref reply, ref vendor_id, .. } if reply == "fine" && vendor_id == "fallback"), "{out:?}");
        assert_eq!(count(&counter), 2, "a bounded prompt retry on the same vendor");
        let breaker = BreakerStore::at(&db_path).load().unwrap();
        assert!(!breaker.is_open("garbled", crate::now_secs()), "an invalid reply is not a breaker failure");
    }

    #[test]
    fn model_incompatible_and_cost_exhausted_fail_over_without_retry() {
        let db_path = scratch_db_path("incompatible");
        let mut db = Database::new();
        sh_vendor(&mut db, "wrong-model", "echo 'model sonnet-9 not found' >&2; exit 1", false);
        sh_vendor(&mut db, "broke", "echo '{\"is_error\": true, \"result\": \"Credit balance too low\"}'", true);
        sh_vendor(&mut db, "ok", "echo yes", false);
        let resolved = resolve_policy(&db, "wrong-model:retries=5,broke:retries=5,ok").unwrap();
        let out = invoke_step(&db_path, &resolved, &opts(10), &request("exec-3", "s", 1, "p"));
        assert!(matches!(out, StepCall::Reply { ref vendor_id, .. } if vendor_id == "ok"), "{out:?}");
        let records = InvocationStore::at(&db_path).for_exec("exec-3").unwrap();
        let statuses: Vec<&str> = records.iter().map(|r| r.status.as_str()).collect();
        assert_eq!(statuses, vec!["incompatible", "cost-exhausted", "completed"]);
    }

    /// The 22 October 2026 incident, at the layer where it did its damage.
    ///
    /// claude exited non-zero with its own envelope on stdout: `is_error`,
    /// `duration_api_ms` 0 because the sandbox it ran in had no egress proxy,
    /// and the session id `2883555c-4a9f-402f-…`. The `402f` in that id was
    /// read as an HTTP 402, so the run was recorded cost-exhausted, the
    /// claude breaker opened for an hour, and twelve features parked on an
    /// account that was fine. The reply is captured whole in
    /// `crates/agent/tests/fixtures/claude-session-id-402.json`; the fields
    /// that decide the class are inline here so this test stands alone.
    #[test]
    fn a_sandbox_with_no_egress_is_transport_not_a_spent_account() {
        let db_path = scratch_db_path("no-egress");
        let mut db = Database::new();
        let envelope = "{\"type\":\"result\",\"subtype\":\"error_during_execution\",\
             \"is_error\":true,\"duration_ms\":1943,\"duration_api_ms\":0,\"num_turns\":1,\
             \"result\":\"API Error: Connection error.\",\
             \"session_id\":\"2883555c-4a9f-402f-9b1f-5029e4c3b503\",\"total_cost_usd\":0}";
        sh_vendor(&mut db, "claude", &format!("echo '{envelope}'; exit 1"), true);
        let spec = "!failover-after=1;open=3600;open-cap=3600,claude";
        let resolved = resolve_policy(&db, spec).unwrap();
        let out = invoke_step(&db_path, &resolved, &opts(10), &request("exec-no-egress", "s", 1, "p"));
        let StepCall::Exhausted { message, .. } = out else {
            panic!("{out:?}");
        };

        // The reply carries no account fact and no provider fact, so neither
        // the record nor the breaker may claim one.
        let records = InvocationStore::at(&db_path).for_exec("exec-no-egress").unwrap();
        let statuses: Vec<&str> = records.iter().map(|r| r.status.as_str()).collect();
        assert_eq!(statuses, vec!["transport"], "{records:?}");
        let breaker = BreakerStore::at(&db_path).load().unwrap();
        assert_eq!(breaker.state("claude").last_failure, Some(FailureClass::Transport));

        // And the parked message says what claude said. On 22 October the
        // operator had only the head of the envelope to read, which is why
        // the recovery was nine hours of hand-editing sidecar JSON.
        assert!(message.contains("API Error: Connection error."), "{message}");
        assert!(message.contains(forge_agent::breaker::API_NEVER_REACHED), "{message}");
        assert!(!message.contains("2883555c"), "the id is not in front of the operator: {message}");
    }

    #[test]
    fn a_cost_ceiling_in_the_policy_skips_a_spent_vendor() {
        let db_path = scratch_db_path("ceiling");
        let mut db = Database::new();
        sh_vendor(&mut db, "pricey", "echo pricey", false);
        sh_vendor(&mut db, "cheap", "echo cheap", false);
        let mut spent = CircuitBreaker::default();
        spent.record_success("pricey", 5.0);
        BreakerStore::at(&db_path).save(&spent).unwrap();
        let resolved = resolve_policy(&db, "pricey:max-usd=1,cheap").unwrap();
        let out = invoke_step(&db_path, &resolved, &opts(10), &request("exec-4", "s", 1, "p"));
        assert!(matches!(out, StepCall::Reply { ref reply, .. } if reply == "cheap"), "{out:?}");
        assert!(InvocationStore::at(&db_path)
            .for_exec("exec-4")
            .unwrap()
            .iter()
            .all(|r| r.vendor_id == "cheap"));
    }

    #[test]
    fn an_engineering_failure_does_not_fail_over() {
        let db_path = scratch_db_path("engineering");
        let mut db = Database::new();
        db.vendor_register(
            "missing",
            "forge-no-such-vendor-binary-xyz",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        sh_vendor(&mut db, "ok", "echo yes", false);
        let resolved = resolve_policy(&db, "missing,ok").unwrap();
        let out = invoke_step(&db_path, &resolved, &opts(10), &request("exec-5", "s", 1, "p"));
        let StepCall::Engineering { message } = out else {
            panic!("{out:?}");
        };
        assert!(message.contains("failed to spawn"), "{message}");
        assert!(InvocationStore::at(&db_path)
            .for_exec("exec-5")
            .unwrap()
            .iter()
            .all(|r| r.vendor_id == "missing"));
    }

    #[test]
    fn one_down_vendor_does_not_stall_a_second_feature_on_the_shared_breaker() {
        let db_path = scratch_db_path("isolation");
        let counter = db_path.with_extension("down-calls");
        let mut db = Database::new();
        sh_vendor(
            &mut db,
            "a",
            &format!("echo x >> {}; echo 'connection reset' >&2; exit 1", counter.display()),
            false,
        );
        sh_vendor(&mut db, "b", "echo from-b", false);
        let resolved = resolve_policy(&db, "!failover-after=1,a,b").unwrap();

        let first = invoke_step(&db_path, &resolved, &opts(10), &request("feature-1", "s", 1, "p"));
        assert!(matches!(first, StepCall::Reply { ref vendor_id, .. } if vendor_id == "b"));
        assert_eq!(count(&counter), 1);

        // A different feature, a fresh process-equivalent (new handles), the
        // same plan store: a is never called again while its breaker is open.
        let second = invoke_step(&db_path, &resolved, &opts(10), &request("feature-2", "s", 1, "p"));
        assert!(matches!(second, StepCall::Reply { ref vendor_id, .. } if vendor_id == "b"));
        assert_eq!(count(&counter), 1, "the open breaker kept a out of feature 2's walk");
    }

    /// `ctl-vendor-breaker-operator-controls`: the loop pauses on an
    /// exhausted policy rather than parking the feature in front of it, so
    /// this checks the two facts the pause stands on — the step reports the
    /// exhaustion with the breaker's own next-eligible time, and
    /// `policy_exhausted_until` answers with the same time. The
    /// `RetryPolicy::NotBefore` half is still exercised here because records
    /// older builds wrote are still on disk and still honoured.
    #[test]
    fn exhaustion_reports_the_breakers_next_eligible_time_for_the_loop_to_wait_on() {
        let db_path = scratch_db_path("exhausted");
        let mut db = Database::new();
        sh_vendor(&mut db, "a", "echo 'rate limit' >&2; exit 1", false);
        sh_vendor(&mut db, "b", "echo 'outage' >&2; exit 1", false);
        let spec = "!failover-after=1;open=120;open-cap=120,a,b";
        let resolved = resolve_policy(&db, spec).unwrap();
        let before = crate::now_secs();
        let out = invoke_step(&db_path, &resolved, &opts(10), &request("exec-6", "s", 1, "p"));
        let StepCall::Exhausted { next_eligible_at, message } = out else {
            panic!("{out:?}");
        };
        let next = next_eligible_at.expect("both reopen");
        assert!(next > before && next <= before + 125, "{next} vs {before}");
        assert!(message.starts_with("vendor exhausted"), "{message}");
        assert_eq!(crate::classify_refusal(&message), ParkReason::VendorExhausted);

        // The continuous loop's view: the policy is exhausted until `next`.
        let until = policy_exhausted_until(&db_path, spec, before).expect("all open");
        assert_eq!(until, next);

        // A `NotBefore` record — what older builds parked a vendor-exhausted
        // feature with, and what `workctl unpark --reason vendor-exhausted`
        // now releases — still comes back exactly when the breaker reopens.
        let parking = ParkingStore::at(&db_path);
        let record = parking
            .park(
                "feature-x",
                Some("exec-6".to_string()),
                ParkReason::VendorExhausted,
                "fp".to_string(),
                before,
                RetryPolicy::NotBefore {
                    at_secs: until,
                    probe_secs: 900,
                },
                Some(message),
            )
            .unwrap();
        assert_eq!(record.retry_after(), until);
        assert_eq!(record.resume_trigger(until - 1, "fp"), None);
        assert_eq!(
            record.resume_trigger(until, "fp"),
            Some(crate::parking_store::ResumeTrigger::BackoffElapsed)
        );
        assert!(crate::status::recovery_condition(&record, before).starts_with("vendor eligible again"));
    }

    // --- Exactly-once ---

    #[test]
    fn a_completed_side_effect_step_is_recovered_after_a_timeout_not_re_run() {
        let db_path = scratch_db_path("exactly-once");
        let counter = db_path.with_extension("pushes");
        let mut db = Database::new();
        // Step 1 is the "side-effect" action (think: a push). Step 2's model
        // call will time out.
        counting_vendor(&mut db, "pusher", &counter, "pushed abc");
        sh_vendor(&mut db, "slow", "sleep 5; echo late", false);
        let resolved = resolve_policy(&db, "pusher").unwrap();
        let push = request("exec-7", "push", 1, "push the branch");
        let first = invoke_step(&db_path, &resolved, &opts(10), &push);
        let StepCall::Reply { reply, .. } = first else {
            panic!("{first:?}")
        };
        assert_eq!(reply, "pushed abc");
        assert_eq!(count(&counter), 1);
        // The embedding records what the action did, on the completed record.
        let store = InvocationStore::at(&db_path);
        let done = store.completed_for_key(&push.key()).unwrap().unwrap();
        store
            .attach_side_effect(
                &done.invocation_id,
                StoredSideEffect {
                    kind: "push".to_string(),
                    reference: "refs/heads/f@abc".to_string(),
                    completed: true,
                },
            )
            .unwrap();

        // Step 2 times out.
        let slow = resolve_policy(&db, "slow").unwrap();
        let out = invoke_step(&db_path, &slow, &opts(1), &request("exec-7", "review", 2, "review it"));
        assert!(matches!(out, StepCall::Exhausted { .. }), "{out:?}");
        let timed_out = store.for_exec("exec-7").unwrap().into_iter().find(|r| r.vendor_id == "slow").unwrap();
        assert_eq!(timed_out.status, "timeout");

        // The controller restarts and revisits step 1 with the same inputs:
        // the recorded invocation answers, the side effect is on it, and the
        // action did not run again.
        let again = invoke_step(&db_path, &resolved, &opts(10), &push);
        let StepCall::Reply { reply, recovered, .. } = again else {
            panic!("{again:?}")
        };
        assert!(recovered);
        assert_eq!(reply, "pushed abc");
        assert_eq!(count(&counter), 1, "the push was not replayed");
        let recovered_record = store.completed_for_key(&push.key()).unwrap().unwrap();
        assert_eq!(recovered_record.side_effects.len(), 1);
        assert!(recovered_record.side_effects[0].completed);
    }

    #[test]
    fn a_run_step_outcome_is_recorded_and_recovered_by_visit() {
        let db_path = scratch_db_path("run-step");
        let step = FlowStep {
            id: "ci".to_string(),
            prompt: String::new(),
            expect: FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: vec!["cargo test".to_string()],
            ..FlowStep::default()
        };
        let req = run_step_request("exec-8", &step, 3);
        assert_eq!(recover_run_step(&db_path, &req), None);
        record_run_step(&db_path, &req, "{\"conclusion\":\"success\"}", 50).unwrap();
        assert_eq!(recover_run_step(&db_path, &req).as_deref(), Some("{\"conclusion\":\"success\"}"));
        let other_visit = run_step_request("exec-8", &step, 4);
        assert_eq!(recover_run_step(&db_path, &other_visit), None, "a later visit is a new action");
        let rec = InvocationStore::at(&db_path).completed_for_key(&req.key()).unwrap().unwrap();
        assert_eq!(rec.vendor_id, RUN_STEP_VENDOR);
        assert_eq!(rec.side_effects[0].kind, "run-step");
        assert!(rec.side_effects[0].completed);
    }

    #[test]
    fn a_started_but_unfinished_invocation_is_not_recovered_as_a_reply() {
        // The controller died between persisting "started" and the call
        // returning: on restart the step is asked again, never answered from
        // a record with no output.
        let db_path = scratch_db_path("restart-started");
        let mut db = Database::new();
        sh_vendor(&mut db, "a", "echo fresh", false);
        let resolved = resolve_policy(&db, "a").unwrap();
        let req = request("exec-9", "s", 1, "p");
        InvocationStore::at(&db_path)
            .put(&StoredInvocation {
                key: req.key(),
                invocation_id: format!("{}-1", req.key()),
                exec_id: "exec-9".to_string(),
                step_id: "s".to_string(),
                step_number: 1,
                vendor_id: "a".to_string(),
                model: None,
                attempt: 1,
                input_digest: req.input_digest(),
                status: "started".to_string(),
                output: None,
                cost_usd: 0.0,
                tokens: 0,
                side_effects: Vec::new(),
                detail: None,
                started_at: 1,
                finished_at: None,
            })
            .unwrap();
        let out = invoke_step(&db_path, &resolved, &opts(10), &req);
        assert!(matches!(out, StepCall::Reply { ref reply, recovered: false, .. } if reply == "fresh"), "{out:?}");
    }

    /// `workctl-vendor-login-profiles`: a failover hop runs under the sandbox
    /// of the vendor that actually runs. The first vendor's wrapper refuses
    /// with a rate limit, so the call fails over; the second vendor answers
    /// only when it runs without that wrapper, so the first wrapper leaking
    /// into the second hop fails this test.
    #[test]
    fn a_failover_hop_runs_under_its_own_vendors_sandbox() {
        let db_path = scratch_db_path("hop-sandbox");
        let mut db = Database::new();
        sh_vendor(&mut db, "limited", "echo limited", false);
        sh_vendor(&mut db, "healthy", "echo answered", false);
        let resolved = resolve_policy(&db, "!failover-after=1;backoff=0,limited,healthy").unwrap();
        let wrapper = |script: &str| {
            ["sh", "-c", script, "wrap", "{cmd}"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<String>>()
        };
        let sandboxes = VendorSandboxes::from([
            ("limited".to_string(), Some(wrapper("echo '429 rate limit exceeded' >&2; exit 1"))),
            ("healthy".to_string(), None),
        ]);
        let resolved = resolved.with_sandboxes(Some(sandboxes));
        let out = invoke_step(&db_path, &resolved, &opts(10), &request("exec-hop", "plan", 1, "do it"));
        let StepCall::Reply { reply, vendor_id, .. } = out else {
            panic!("{out:?}");
        };
        assert_eq!(vendor_id, "healthy");
        assert_eq!(reply, "answered");
    }

    /// A vendor the sandbox map does not name is refused by name rather than
    /// run under some other vendor's wrapper; with no map, the caller's own
    /// options decide, as before.
    #[test]
    fn an_unmapped_vendor_is_refused_not_run_under_another_wrapper() {
        let sandboxes = VendorSandboxes::from([("a".to_string(), None)]);
        assert_eq!(sandbox_of(Some(&sandboxes), "a"), Ok(None));
        let err = sandbox_of(Some(&sandboxes), "b").unwrap_err();
        assert!(err.contains("vendor b has no sandbox prepared"), "{err}");
        assert_eq!(sandbox_of(None, "b"), Ok(None));
        assert!(!any_sandboxed(Some(&sandboxes)));
    }

    /// The flow's own `vendor:` field picks the policy a run covers, and the
    /// command line's vendor applies only to a flow that names none.
    #[test]
    fn the_flow_vendor_field_chooses_the_policy_the_sandboxes_cover() {
        let mut db = Database::new();
        db.register_flow("with-vendor", "with-vendor", Some("claude-lg".to_string()), "name: with-vendor\n", Vec::new());
        db.register_flow("no-vendor", "no-vendor", None, "name: no-vendor\n", Vec::new());
        assert_eq!(effective_spec(&db, "with-vendor", "claude-sd"), "claude-lg");
        assert_eq!(effective_spec(&db, "no-vendor", "claude-sd"), "claude-sd");
        assert_eq!(effective_spec(&db, "missing", "claude-sd"), "claude-sd");
    }
