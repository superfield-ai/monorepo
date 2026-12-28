//! One organization against another's hosted forge (`platform/docs/architecture.md`, "Tenants and Git ingress", rule 7,
//! and "The forge, off by default"; feature `platform-forge-tenant-separation-tests`).
//!
//! Two organizations on one Platform hold the same things: a project, a pushed repository, tickets, a merge queue with
//! a landing, a question and a green candidate, registered workflows, CI runs with logs, page versions, a live board
//! with entries, and a filled build store. Every text of one organization holds its own word ([`VICTIM`] or
//! [`ATTACKER`]), so a leak shows. The attacker's agent and the browser it is paired with then ask for the victim's
//! things. An answer has to be, but for the id that was sent, the answer to the same request about an id that nobody
//! has. The requests are well formed: each one is the request that the victim's own agent sends with success, or up to
//! one named later refusal ([`request`]). The cases come from `api::OPERATIONS`, so an operation without a case fails.
//!
//! Real here: Postgres, the shipped Platform binary with its worker, dispatcher, queue thread and build store thread,
//! `git`, and ctl's `forgectl`, `forgectl-hosted-plan`, `flowd_platform_executor` and `forge-rustc-cache`. The projects
//! are the kind an agent makes: Platform starts the plan service of each (`project_plans`).
//!
//! What stands in, and what these tests therefore do not prove. The evidence is advisory: it is about the API, the
//! worker and the pages.
//!
//! - flowd is `ctl/crates/hosted-plan/examples/landing_test_flowd.rs`. Its steps run as plain local processes. Nothing
//!   here proves that a job, a sandbox, flowd or the host keeps two organizations apart.
//! - flowd's steps write no build store, so a store has real budgets, builds and records, and no compiled crate.
//! - Differences in time are out of scope.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, Ordering};

use common::forge::*;
use serde_json::{json, Value};
use superfield_platform::forge::api::{self, Effect, Standing};
use superfield_platform::forge::views;

const VICTIM: &str = "quokka";
const ATTACKER: &str = "walrus";
const INSTALLATION: &str = "inst-landing-test";
const SEED: [u8; 32] = [23u8; 32];
const KEY_ID: &str = "rk-00000000000000ee";
const TRUNK: &str = "refs/heads/main";
/// The tickets of each organization, each named `<word>-<this>`. Each command has one of its own, so that no command
/// of the owner spoils the request of the next.
const TICKETS: [&str; 11] = [
    "close", "land", "conflict", "ready", "leave", "enter", "edit", "tick", "untick", "evidence",
    "withdraw",
];

// ---- Two organizations ----

/// One organization with everything the forge holds for it.
struct Org {
    word: &'static str,
    who: Paired,
    origin: String,
    project: String,
    /// The name of its repository.
    repository: String,
    clone: PathBuf,
    bare: PathBuf,
    /// The registered workflow that lands, and one more.
    landing: String,
    other: String,
    /// The commit of the ticket at the head of the line, composed on trunk, and its green run.
    candidate: String,
    candidate_run: String,
    /// A run that the agent filed itself.
    run: String,
    /// The run that landed the first ticket, and trunk since then.
    landed_run: String,
    trunk: String,
    /// The live page document, and an older one.
    live_page: String,
    old_page: String,
    entry: String,
    /// The open question, and the blob that settles it.
    term: String,
    blob: String,
}

/// One request, with nothing said about who sends it.
#[derive(Debug, Clone)]
struct Request {
    method: &'static str,
    path: String,
    body: Option<Value>,
}

impl Request {
    fn text(&self) -> String {
        let body = self.body.as_ref().map(Value::to_string);
        format!("{} {}", self.path, body.unwrap_or_default())
    }
}

fn get(path: String) -> Request {
    Request {
        method: "GET",
        path,
        body: None,
    }
}

fn post(path: String, body: Value) -> Request {
    Request {
        method: "POST",
        path,
        body: Some(body),
    }
}

fn nobody() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn nowhere() -> String {
    sha256(nobody().as_bytes())
}

impl Org {
    /// The name of one of its things.
    fn name(&self, what: &str) -> String {
        format!("{}-{what}", self.word)
    }

    fn at(&self, path: &str) -> String {
        format!("/v1/projects/{}/{path}", self.project)
    }

    /// Send `request` as this organization's agent, under a new idempotency key.
    fn send(&self, request: &Request) -> Reply {
        let key = nobody();
        call(
            &format!("{}{}", self.origin, request.path),
            request.method,
            &self.who.token,
            request.body.is_some().then_some(&key),
            request.body.as_ref(),
        )
    }

    /// Send `request` as this organization's paired browser, which takes `accept`.
    fn browse(&self, request: &Request, accept: &str) -> Reply {
        let said = common::browser::call_with(
            &format!("{}{}", self.origin, request.path),
            request.method,
            Some(&self.who.cookie),
            &[("Accept", accept)],
            request.body.as_ref(),
        );
        Reply {
            status: said.status,
            body: said.body,
        }
    }

    fn read(&self, path: &str) -> Value {
        self.send(&get(self.at(path))).ok(200)
    }

    fn command(&self, path: &str, body: Value, status: u16) -> Value {
        self.send(&post(self.at(path), body)).ok(status)
    }

    fn ticket(&self, ticket: &str) -> Value {
        self.read(&format!("tickets/{ticket}"))["ticket"].take()
    }

    /// The body that names the only criterion of `ticket` at its revision now.
    fn criterion(&self, ticket: &str, evidence: Option<&str>) -> Value {
        let t = self.ticket(ticket);
        let c = &t["criteria"][0];
        let mut body = json!({ "revision": t["revision"], "group": c["group"], "item": c["item"] });
        if let Some(evidence) = evidence {
            body["evidence"] = evidence.into();
        }
        body
    }

    fn commit(&self, file: &str, text: &str) -> String {
        std::fs::write(self.clone.join(file), text).unwrap();
        git_ok(None, &self.clone, &["add", "-A"]);
        git_ok(
            None,
            &self.clone,
            &["commit", "-qm", &format!("{} {file}", self.word)],
        );
        git_ok(None, &self.clone, &["rev-parse", "HEAD"])
    }

    fn push(&self, refspec: &str) {
        let url = format!(
            "{}/git/{}/{}.git",
            self.origin, self.who.tenant, self.repository
        );
        git_ok(
            Some(&self.who.token),
            &self.clone,
            &["push", "-q", &url, refspec],
        );
    }

    /// The commit a branch of the remote is at.
    fn head(&self, branch: &str) -> String {
        git_ok(
            None,
            &self.bare,
            &["rev-parse", &format!("refs/heads/{branch}")],
        )
    }

    /// File a run, and answer its id.
    fn file(&self, commit: &str, workflow: &str) -> String {
        let body = json!({ "repository": self.repository, "commit_sha": commit, "operation": "test",
            "workflow_version": workflow });
        let filed = self.send(&post("/v1/ci/runs".into(), body)).ok(201);
        filed["request_id"].as_str().unwrap().to_string()
    }

    fn status(&self, run: &str) -> String {
        let doc = self.send(&get(format!("/v1/requests/{run}"))).ok(200);
        doc["status"].as_str().unwrap().to_string()
    }

    fn green(&self, run: &str) {
        wait_for("a green run", || match self.status(run).as_str() {
            "succeeded" => Ok(()),
            "failed" => panic!(
                "{}",
                self.send(&get(format!("/v1/requests/{run}/results"))).body
            ),
            other => Err(other.to_string()),
        });
    }

    /// Register a workflow of one step that says the organization's word. Answers its version.
    fn register(&self, name: &str, command: &str) -> String {
        let (name, command) = (
            self.name(name),
            format!("echo {}-log-of-{name}; {command}", self.word),
        );
        let (file, version) = flow(&name, &command);
        let path = format!(".forgectl/{name}.yaml");
        self.command(
            "workflows",
            json!({ "name": name, "path": path, "file": file }),
            201,
        );
        version
    }

    /// A project with a repository, whose main and ticket branches are pushed. The forge has not been asked for it.
    fn create(server: &mut Server, word: &'static str, gate: &str) -> Org {
        let who = server.join();
        let mut org = Org {
            word,
            origin: server.origin.clone(),
            project: String::new(),
            repository: format!("{word}-repo"),
            clone: server.dir.0.join(format!("clone-{word}")),
            bare: PathBuf::new(),
            landing: String::new(),
            other: String::new(),
            candidate: String::new(),
            candidate_run: String::new(),
            run: String::new(),
            landed_run: String::new(),
            trunk: String::new(),
            live_page: String::new(),
            old_page: String::new(),
            entry: String::new(),
            term: String::new(),
            blob: String::new(),
            who,
        };
        let named = json!({ "name": org.name("project") });
        let made = org.send(&post("/v1/projects".into(), named)).ok(201);
        org.project = made["project_id"].as_str().unwrap().to_string();
        org.send(&post("/v1/repos".into(), json!({ "name": org.repository })))
            .ok(201);
        org.command("repos", json!({ "repository": org.repository }), 200);
        org.command("services/ci/enable", json!({ "service": "ci" }), 200);
        org.bare = server
            .dir
            .0
            .join("data/repos")
            .join(&org.who.tenant)
            .join(format!("{}.git", org.repository));

        std::fs::create_dir_all(org.clone.join(".forgectl")).unwrap();
        git_ok(None, &org.clone, &["init", "-q", "-b", "main"]);
        std::fs::write(org.clone.join(".forgectl/gate.yaml"), gate).unwrap();
        let base = org.commit(&org.name("shared.txt"), &org.name("base"));
        for ticket in TICKETS.iter().chain(["new", "answer"].iter()) {
            // The first landing brings the work of `close` to trunk, and `tickets.close` wants such a ticket.
            let from = if *ticket == "land" {
                org.branch("close")
            } else {
                base.clone()
            };
            git_ok(
                None,
                &org.clone,
                &["checkout", "-q", "-B", &org.branch(ticket), &from],
            );
            match *ticket {
                "land" | "conflict" | "answer" => {
                    org.commit(&org.name("shared.txt"), &org.name(ticket));
                }
                other => {
                    org.commit(&org.name(&format!("{other}.txt")), &org.name(other));
                }
            }
        }
        org.blob = git_ok(
            None,
            &org.clone,
            &[
                "rev-parse",
                &format!("{}:{}", org.branch("answer"), org.name("shared.txt")),
            ],
        );
        org.push(&format!("{base}:{TRUNK}"));
        org.push(&format!("refs/heads/{0}-*:refs/heads/{0}-*", org.word));
        org
    }

    fn branch(&self, ticket: &str) -> String {
        self.name(&format!("branch-{ticket}"))
    }

    /// Everything that needs no look of the queue: the tickets, the line, the workflows and the pages.
    fn fill(&mut self) {
        assert_eq!(self.read("tickets")["tickets"], json!([]));
        self.landing = self.register("landing", "true");
        self.other = self.register("other", "true");
        self.command(
            "queue/landing-workflow",
            json!({ "workflow_version": self.landing }),
            200,
        );
        for ticket in TICKETS {
            self.command(
                "tickets",
                json!({ "ticket": self.name(ticket), "branch": self.branch(ticket), "fields": {
                    "problem": self.name("problem"), "criteria": self.name("criterion"),
                    "handoff": self.name("handoff") } }),
                201,
            );
        }
        for ticket in ["close", "land", "ready", "untick", "evidence"] {
            let id = self.name(ticket);
            let body = self.criterion(&id, Some(&self.name("proof")));
            self.command(&format!("tickets/{id}/criteria/complete"), body, 200);
        }
        for ticket in ["close", "land", "conflict", "ready", "leave"] {
            let body =
                json!({ "ticket": self.name(ticket), "head_oid": self.head(&self.branch(ticket)) });
            self.command("queue", body, 200);
            if ticket == "close" {
                self.command(
                    &format!("queue/{}/leave", self.name(ticket)),
                    json!({}),
                    200,
                );
            }
        }
        self.old_page = self.store_page("older");
        self.live_page = self.store_page("newer");
        self.command(
            "pages/live",
            json!({ "digest": self.live_page, "expect_live": null }),
            200,
        );
        for n in ["first", "second"] {
            let said = self.command("pages/entries", self.entry_body(n), 201);
            self.entry = said["entry"]["id"].as_str().unwrap().to_string();
        }
    }

    fn entry_body(&self, n: &str) -> Value {
        json!({ "topic": "now", "title": self.name(&format!("{n}-title")),
            "detail": self.name("detail"), "state": "info" })
    }

    fn page_document(&self, heading: &str) -> Value {
        let mut document = views::example();
        document["board"]["surfaces"]["desktop"]["children"][0]["props"]["text"] =
            self.name(heading).into();
        document
    }

    fn store_page(&self, heading: &str) -> String {
        let said = self.command("pages/versions", self.page_document(heading), 201);
        said["digest"].as_str().unwrap().to_string()
    }

    /// Wait for the green candidate of `ticket`. Answers its commit and its run.
    fn composed(&self, ticket: &str) -> (String, String) {
        let path = format!("queue/candidates/{}", self.name(ticket));
        wait_for("a green candidate", || {
            let said = self.read(&path);
            let c = &said["candidate"];
            let run = &c["runs"][0];
            if run["status"] == "failed" {
                let id = run["request_id"].as_str().unwrap();
                let results = self.send(&get(format!("/v1/requests/{id}/results")));
                let runs = self.send(&get(format!("/v1/ci/runs?project_id={}", self.project)));
                panic!("{path}: {}\n{}", results.body, runs.body);
            }
            match (c["candidate_oid"].as_str(), run["request_id"].as_str()) {
                (Some(oid), Some(id)) if run["lands"] == true => {
                    Ok((oid.to_string(), id.to_string()))
                }
                _ => Err(said.to_string()),
            }
        })
    }

    fn land_body(&self) -> Value {
        json!({ "candidate_oid": self.candidate, "request_id": self.candidate_run })
    }

    /// The figures of its build store.
    fn cache(&self) -> Value {
        self.send(&get("/v1/cache".into())).ok(200)["cache"].take()
    }

    /// What no other organization may ever read: its ids, and the commits in both forms.
    fn secrets(&self) -> Vec<String> {
        let mut out = vec![
            self.who.tenant.clone(),
            self.who.agent.clone(),
            self.project.clone(),
            self.landing.clone(),
            self.other.clone(),
            self.candidate_run.clone(),
            self.run.clone(),
            self.landed_run.clone(),
            self.live_page.clone(),
            self.old_page.clone(),
            self.entry.clone(),
            self.blob.clone(),
        ];
        let heads = git_ok(
            None,
            &self.bare,
            &["for-each-ref", "--format=%(objectname)"],
        );
        for oid in heads.lines().chain([self.candidate.as_str()]) {
            out.push(oid[..12].to_string());
        }
        assert!(out.iter().all(|s| s.len() >= 12), "{out:?}");
        out
    }
}

struct World {
    // Fields drop in this order: the adapter and flowd before Platform's scratch and database.
    _executor: Proc,
    _flowd: Proc,
    server: Server,
    victim: Org,
    attacker: Org,
}

impl World {
    /// Two filled organizations at rest: no run is under way, and neither the queue nor the build store has work.
    fn start(tag: &str) -> World {
        let programs = programs();
        let keys = format!("{KEY_ID}:{}", public_key_hex(&SEED));
        let mut server = Server::prepare(tag, keys.clone());
        let root = server.dir.0.clone();
        let home = root.join("home");
        make_home(&home);
        let dir = |name: &str| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (flowd_dir, admissions, repos) =
            (dir("flowd"), dir("flowd/admissions"), dir("data/repos"));
        std::fs::write(flowd_dir.join("seed"), SEED).unwrap();
        let (gate, gate_version) = flow("gate", "true");
        let policy = format!(
            "projects: []\nhosted_projects:\n  admissions_dir: {admissions}\n  repositories_root: {repos}\n  \
             parent_sessions: [plan, executor]\n  check_reuse: {{max_age_hours: 720}}\n  template:\n    protected_destination: {TRUNK}\n    \
             gate_flow: {{name: gate, path: .forgectl/gate.yaml, digest: \"{gate_version}\"}}\n    \
             image: ci@sha256:{image}\n    builder_image: docker:27\n    policy_version: ci-policy/1\n    \
             trusted_executors:\n      - key_id: {KEY_ID}\n        public_key: \"{public}\"\n",
            admissions = admissions.display(),
            repos = repos.display(),
            image = "1".repeat(64),
            public = public_key_hex(&SEED),
        );
        std::fs::write(flowd_dir.join("policy.yaml"), policy).unwrap();
        let (flowd, endpoint) = start_until(
            ctl_command(&programs.flowd, &home)
                .arg("--dir")
                .arg(&flowd_dir)
                .arg("--policy")
                .arg(flowd_dir.join("policy.yaml"))
                .arg("--seed-file")
                .arg(flowd_dir.join("seed"))
                .args(["--key-id", KEY_ID, "--profile", "protected"])
                // It ends when this pipe closes.
                .stdin(Stdio::piped()),
            &flowd_dir.join("flowd.log"),
            "ready ",
            false,
        );
        let (executor, address) = start_until(
            ctl_command(&programs.executor, &home)
                .env("FLOWD_ENDPOINT", &endpoint)
                .env("FLOWD_INSTALLATION", INSTALLATION)
                .env("FLOWD_TRUST_FILE", flowd_dir.join("ca.crt"))
                .env("FLOWD_CREDENTIAL_FILE", flowd_dir.join("executor.token"))
                .env("FLOWD_TLS_DOMAIN", "localhost")
                .args([
                    "--per-project-sessions",
                    "--listen",
                    "127.0.0.1:0",
                    "--state-dir",
                ])
                .arg(root.join("executor"))
                .stdin(Stdio::null()),
            &root.join("executor.log"),
            "listening on ",
            true,
        );
        server.executor = format!("http://{address}");

        server.restart();
        let mut victim = Org::create(&mut server, VICTIM, &gate);
        let mut attacker = Org::create(&mut server, ATTACKER, &gate);
        server.forge = Some(json!({
            "pages": { "root": dir("data/pages") },
            "project_plans": {
                "program": programs.plan,
                "forgectl": programs.forgectl,
                "root": dir("data/plans"),
                "ports": { "first": ports(), "count": PORTS },
                "flowd": {
                    "endpoint": endpoint,
                    "installation": INSTALLATION,
                    "trust_file": flowd_dir.join("ca.crt"),
                    "parent_credential_file": flowd_dir.join("plan.token"),
                    "tls_domain": "localhost",
                    "admissions_dir": admissions,
                    "landing_receipt_keys": keys,
                    "gate_socket": flowd_dir.join("gate.sock"),
                },
            },
        }));
        server.restart();
        let mut both = [&mut victim, &mut attacker];
        for org in &mut both {
            org.origin = server.origin.clone();
            org.fill();
        }
        // The first ticket lands. The second then meets a conflict, and the third becomes the candidate.
        for org in &mut both {
            let (candidate, run) = org.composed("land");
            let path = format!("queue/{}/land", org.name("land"));
            let body = json!({ "candidate_oid": candidate, "request_id": run });
            org.command(&path, body, 200);
            (org.trunk, org.landed_run) = (candidate, run);
            assert_eq!(org.head("main"), org.trunk);
        }
        for org in &mut both {
            (org.candidate, org.candidate_run) = org.composed("ready");
            let question = org.read(&format!("queue/questions/{}", org.name("conflict")));
            let term = question["question"]["term"].as_str();
            org.term = term.unwrap_or_else(|| panic!("{question}")).to_string();
            org.run = org.file(&org.trunk, &org.other);
            org.green(&org.run);
        }
        // The build store starts once the queue has no run under way. flowd runs one attempt of a project at a time,
        // and the adapter's repeat of a begin that met a busy slot fails its run with `execution not found`
        // (`docs/prototypes/forge-build-checklist.md`, "CI for every project that Platform starts").
        server.forge.as_mut().unwrap()["build_store"] = json!({
            "program": programs.cache,
            "root": dir("data/store"),
            "max_budget_bytes": 1u64 << 30,
            "flowd_builds": { "settle_after_secs": 5, "projects": [both[0].project, both[1].project] },
        });
        server.restart();
        for org in &mut both {
            org.origin = server.origin.clone();
            org.read("tickets");
        }
        for (org, budget) in both.iter().zip([111_111_111u64, 222_222_222]) {
            wait_for("the build of trunk in the store", || {
                let cache = org.cache();
                let built = cache["jobs"]
                    .as_array()
                    .is_some_and(|jobs| jobs.iter().any(|j| j["commit"] == org.trunk.as_str()));
                let store = root.join("data/store").join(&org.who.tenant);
                if built && !store.join("trunk-job.json").exists() {
                    Ok(())
                } else {
                    Err(cache.to_string())
                }
            });
            org.send(&post("/v1/cache/budget".into(), json!({ "bytes": budget })))
                .ok(200);
        }
        World {
            _executor: executor,
            _flowd: flowd,
            server,
            victim,
            attacker,
        }
    }

    /// Everything the forge holds for `org`, by name.
    fn snapshot(&mut self, victim: bool) -> BTreeMap<String, String> {
        let org = if victim { &self.victim } else { &self.attacker };
        let (tenant, project) = (org.who.tenant.as_str(), org.project.as_str());
        let mut out = BTreeMap::new();
        let refs = git_ok(None, &org.bare, &["for-each-ref"]);
        out.insert("git refs".to_string(), refs);
        // The plan service's own words.
        for path in [
            "tickets",
            "queue",
            "queue/questions",
            "queue/landings",
            "workflows",
            "pages",
            "pages/versions",
            "pages/entries",
        ] {
            out.insert(path.to_string(), org.read(path).to_string());
        }
        for ticket in TICKETS {
            for path in ["tickets", "queue/candidates"] {
                let path = format!("{path}/{}", org.name(ticket));
                out.insert(path.clone(), org.read(&path).to_string());
            }
        }
        // Its files: the page store, the build store, and the settings of its project.
        let data = self.server.dir.0.join("data");
        for dir in ["pages", "store"] {
            tree(&data.join(dir).join(tenant), &mut out);
        }
        for file in ["landing-workflow", "prototype-check-selection"] {
            let file = data.join("plans").join(project).join(file);
            let text = std::fs::read_to_string(&file).unwrap_or_else(|_| "no file".into());
            out.insert(file.display().to_string(), text);
        }
        // Every row of every table that names a tenant or a project, and each audit row that says something was done.
        let db = &mut self.server.db;
        let tables = db
            .query(
                "select c.table_name, c.column_name from information_schema.columns c
                 join information_schema.tables t using (table_schema, table_name)
                 where c.table_schema = 'public' and t.table_type = 'BASE TABLE'
                   and c.column_name in ('tenant_id', 'project_id')
                 order by 1, 2",
                &[],
            )
            .unwrap();
        assert!(tables.rows.len() > 10, "{:?}", tables.rows);
        for row in &tables.rows {
            let (table, column) = (row[0].as_deref().unwrap(), row[1].as_deref().unwrap());
            let id = if column == "tenant_id" {
                tenant
            } else {
                project
            };
            let rows = db
                .query(
                    &format!(
                        "select coalesce(string_agg(t::text, E'\\n' order by t::text), '') from {table} t
                         where {column}::text = $1"
                    ),
                    &[Some(id)],
                )
                .unwrap();
            let rows = rows.rows[0][0].clone().unwrap();
            out.insert(format!("rows of {table} by {column}"), rows);
        }
        let done = db
            .query(
                "select coalesce(string_agg(a::text, E'\\n' order by id), '') from audit_log a
                 where result = 'allowed' and (a::text like '%' || $1 || '%' or a::text like '%' || $2 || '%')",
                &[Some(tenant), Some(project)],
            )
            .unwrap();
        out.insert("audit rows".into(), done.rows[0][0].clone().unwrap());
        out
    }

    #[track_caller]
    fn unchanged(&mut self, before: &BTreeMap<String, String>, victim: bool, after: &str) {
        let now = self.snapshot(victim);
        for name in before.keys().chain(now.keys()) {
            assert_eq!(
                before.get(name),
                now.get(name),
                "{name} changed after {after}"
            );
        }
    }

    /// Hold the attacker's answer to `asked`, which names something of the victim's, to the answer to `missing`, the
    /// same request about something nobody has. `ids` are the two values that differ.
    #[track_caller]
    fn same_as_missing(
        &self,
        what: &str,
        ids: (&str, &str),
        asked: (&Request, &Reply),
        missing: (&Request, &Reply),
    ) {
        let blank = |text: &str| text.replace(ids.0, "<id>").replace(ids.1, "<id>");
        assert_eq!(
            blank(&asked.0.text()),
            blank(&missing.0.text()),
            "{what}: the two requests differ in one id"
        );
        assert_eq!(
            (asked.1.status, blank(&asked.1.body)),
            (missing.1.status, blank(&missing.1.body)),
            "{what}: {}",
            asked.0.text()
        );
        self.no_leak(what, asked.0, asked.1);
    }

    /// No word and no id of the victim's is in `reply`, but for what the attacker itself sent.
    #[track_caller]
    fn no_leak(&self, what: &str, request: &Request, reply: &Reply) {
        let sent = request.text();
        let in_a_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        for word in reply.body.split(|c| !in_a_word(c)) {
            assert!(
                !word.to_ascii_lowercase().contains(VICTIM) || sent.contains(word),
                "{what}: {sent} was told {word:?}: {}",
                reply.body
            );
        }
        for secret in self.victim.secrets() {
            assert!(
                !reply.body.contains(&secret) || sent.contains(&secret),
                "{what}: {sent} was told {secret}: {}",
                reply.body
            );
        }
    }
}

const PORTS: u16 = 8;

/// The first of [`PORTS`] ports for the plan services of one world, under the range the kernel hands out. Platform takes
/// only ports of it that are free.
fn ports() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let slot = (std::process::id() % 100) as u16 * 10 + NEXT.fetch_add(1, Ordering::Relaxed);
    20_000 + slot * PORTS
}

/// The content of every file under `dir`, by path.
fn tree(dir: &Path, out: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            tree(&path, out);
        } else {
            out.insert(
                path.display().to_string(),
                sha256(&std::fs::read(&path).unwrap()),
            );
        }
    }
}

// ---- The cases ----

/// The ids that a request names. `None` is the organization's own.
#[derive(Debug, Clone, Default)]
struct Names {
    project: Option<String>,
    owner: Option<String>,
    repository: Option<String>,
    run: Option<String>,
    ticket: Option<String>,
}

/// What a request of an operation names, so what another organization must not reach by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    Project,
    /// A repository by its owner and its name.
    Owner,
    /// A repository of the caller's organization by its name.
    Repository,
    Run,
    /// Nothing: it is about the caller's own organization.
    Caller,
}

/// The request of the operation `id` about `org`'s things, with what it names and what the owner's own agent is
/// answered: a status and, for a refusal, its name. `None` is an operation without a case.
fn request(id: &str, org: &Org, names: &Names) -> Option<(Request, By, u16, &'static str)> {
    let project = names.project.as_ref().unwrap_or(&org.project);
    let at = |path: String| format!("/v1/projects/{project}/{path}");
    let ticket = |own: &str| names.ticket.clone().unwrap_or_else(|| org.name(own));
    let on = |own: &str, path: &str| at(format!("tickets/{}{path}", ticket(own)));
    let revision = |own: &str| org.ticket(&org.name(own))["revision"].clone();
    let owner = names.owner.as_ref().unwrap_or(&org.who.tenant);
    let repository = names.repository.as_ref().unwrap_or(&org.repository);
    let run = names.run.as_ref().unwrap_or(&org.run);
    let code = |path: String| format!("/v1/repos/{owner}/{repository}/branches{path}");
    let evidence = org.name("new-proof");
    let ok = |request, by| Some((request, by, 200, ""));
    let made = |request| Some((request, By::Project, 201, ""));
    match id {
        "code.branches" => ok(get(code(String::new())), By::Owner),
        "code.commits" => ok(
            get(code(format!("/{}/commits", org.branch("edit")))),
            By::Owner,
        ),
        "workflows.list" => ok(get(at("workflows".into())), By::Project),
        "workflows.read" => ok(get(at(format!("workflows/{}", org.landing))), By::Project),
        "workflows.register" => {
            let name = org.name("new");
            let (file, _) = flow(&name, "true");
            let path = format!(".forgectl/{name}.yaml");
            let body = json!({ "name": name, "path": path, "file": file });
            made(post(at("workflows".into()), body))
        }
        "ci.runs" => ok(
            get(format!("/v1/ci/runs?project_id={project}")),
            By::Project,
        ),
        "ci.memory" => ok(get(on("ready", "/checks")), By::Project),
        "ci.memory_log" => ok(get(at("ci/memory".into())), By::Project),
        "ci.set_selection" => ok(
            post(
                at("ci/selection".into()),
                json!({ "prototype_select_checks": true }),
            ),
            By::Project,
        ),
        "ci.run" => ok(get(format!("/v1/requests/{run}")), By::Run),
        "ci.submit" => Some((
            post(
                "/v1/ci/runs".into(),
                json!({ "repository": repository, "commit_sha": org.trunk, "operation": "test",
                    "workflow_version": org.other }),
            ),
            By::Repository,
            201,
            "",
        )),
        "ci.cancel" => Some((
            post(format!("/v1/requests/{run}/cancel"), json!({})),
            By::Run,
            409,
            "already_terminal",
        )),
        "tickets.list" => ok(get(at("tickets".into())), By::Project),
        "tickets.read" => ok(get(on("ready", "")), By::Project),
        "tickets.write_set" => ok(get(on("ready", "/write-set")), By::Project),
        "tickets.overlaps" => ok(get(on("ready", "/overlaps")), By::Project),
        "tickets.open" => made(post(
            at("tickets".into()),
            json!({ "ticket": org.name("new"), "branch": org.branch("new"), "fields": {
                "problem": org.name("problem"), "criteria": org.name("criterion") } }),
        )),
        "tickets.edit" => ok(
            post(
                on("edit", ""),
                json!({ "revision": revision("edit"), "fields": { "problem": org.name("edited") } }),
            ),
            By::Project,
        ),
        "tickets.close" => ok(
            post(
                on("close", "/close"),
                json!({ "revision": revision("close") }),
            ),
            By::Project,
        ),
        "tickets.apply_template" => Some((
            post(on("edit", "/template"), json!({})),
            By::Project,
            501,
            "forge_ticket_templates_unbuilt",
        )),
        "tickets.complete_criterion" => ok(
            post(
                on("tick", "/criteria/complete"),
                org.criterion(&org.name("tick"), Some(&evidence)),
            ),
            By::Project,
        ),
        "tickets.reopen_criterion" => ok(
            post(
                on("untick", "/criteria/reopen"),
                org.criterion(&org.name("untick"), None),
            ),
            By::Project,
        ),
        "tickets.set_criterion_evidence" => ok(
            post(
                on("evidence", "/criteria/evidence"),
                org.criterion(&org.name("evidence"), Some(&evidence)),
            ),
            By::Project,
        ),
        "tickets.request_withdrawal" => ok(
            post(
                on("withdraw", "/withdrawal"),
                json!({ "revision": revision("withdraw"), "reason": org.name("reason") }),
            ),
            By::Project,
        ),
        "queue.read" => ok(get(at("queue".into())), By::Project),
        "queue.candidate" => ok(
            get(at(format!("queue/candidates/{}", ticket("ready")))),
            By::Project,
        ),
        "queue.questions" => ok(get(at("queue/questions".into())), By::Project),
        "queue.landings" => ok(get(at("queue/landings".into())), By::Project),
        "queue.question" => ok(
            get(at(format!("queue/questions/{}", ticket("conflict")))),
            By::Project,
        ),
        "queue.enter" => ok(
            post(
                at("queue".into()),
                json!({ "ticket": ticket("enter"), "head_oid": org.head(&org.branch("enter")) }),
            ),
            By::Project,
        ),
        "queue.leave" => ok(
            post(at(format!("queue/{}/leave", ticket("leave"))), json!({})),
            By::Project,
        ),
        "queue.land" => ok(
            post(
                at(format!("queue/{}/land", ticket("ready"))),
                org.land_body(),
            ),
            By::Project,
        ),
        "queue.finish_landing" => Some((
            post(
                at(format!("queue/{}/finish-landing", ticket("leave"))),
                json!({ "candidate_oid": org.candidate }),
            ),
            By::Project,
            409,
            "forge_no_interrupted_landing",
        )),
        "queue.answer" => ok(
            post(
                at(format!("queue/questions/{}/answer", ticket("conflict"))),
                json!({ "term": org.term, "resolution_blob": org.blob }),
            ),
            By::Project,
        ),
        "queue.set_policy" => ok(
            post(
                at("queue/policy".into()),
                json!({ "policy": "serial", "split_budget": 7, "lock_out_older_forgectl": true }),
            ),
            By::Project,
        ),
        "queue.set_landing_workflow" => ok(
            post(
                at("queue/landing-workflow".into()),
                json!({ "workflow_version": org.other }),
            ),
            By::Project,
        ),
        "cache.stats" => ok(get("/v1/cache".into()), By::Caller),
        "cache.set_budget" => ok(
            post("/v1/cache/budget".into(), json!({ "bytes": 333_333_333 })),
            By::Caller,
        ),
        "pages.read" => ok(get(at("pages".into())), By::Project),
        "pages.versions" => ok(get(at("pages/versions".into())), By::Project),
        "pages.version" => ok(
            get(at(format!("pages/versions/{}", org.old_page))),
            By::Project,
        ),
        "pages.entries" => ok(get(at("pages/entries?topic=now".into())), By::Project),
        "pages.check" => ok(
            post(at("pages/check".into()), org.page_document("checked")),
            By::Project,
        ),
        "pages.put" => made(post(at("pages/versions".into()), org.page_document("put"))),
        "pages.publish" => ok(
            post(
                at("pages/live".into()),
                json!({ "digest": org.old_page, "expect_live": org.live_page }),
            ),
            By::Project,
        ),
        "pages.post_entry" => made(post(at("pages/entries".into()), org.entry_body("third"))),
        _ => None,
    }
}

/// The case of `id` about the victim, and the same request with the one id it is found by replaced by nobody's.
/// `None` for an operation that names nothing.
fn attack(id: &str, org: &Org) -> Option<(Request, Request, (String, String))> {
    let (asked, by, ..) =
        request(id, org, &Names::default()).unwrap_or_else(|| panic!("{id} has no case"));
    let new = nobody();
    let (names, ids) = match by {
        By::Caller => return None,
        By::Project => (
            Names {
                project: Some(new.clone()),
                ..Names::default()
            },
            (org.project.clone(), new),
        ),
        By::Owner => (
            Names {
                owner: Some(new.clone()),
                ..Names::default()
            },
            (org.who.tenant.clone(), new),
        ),
        By::Repository => {
            let new = "nobodys-repo".to_string();
            (
                Names {
                    repository: Some(new.clone()),
                    ..Names::default()
                },
                (org.repository.clone(), new),
            )
        }
        By::Run => (
            Names {
                run: Some(new.clone()),
                ..Names::default()
            },
            (org.run.clone(), new),
        ),
    };
    Some((asked, request(id, org, &names).unwrap().0, ids))
}

#[track_caller]
fn hidden(what: &str, reply: &Reply) {
    assert_eq!(
        (reply.status, reply.json()["error"].as_str()),
        (404, Some("not_found")),
        "{what}: {}",
        reply.body
    );
}

// ---- The criteria ----

/// Criteria 1 and 2. The attacker sends each request while it would still take effect. The owner then sends the very same
/// request and it does. The attacker sends it once more.
#[test]
fn no_operation_reaches_another_organizations_forge() {
    let mut w = World::start("operations");
    let before = w.snapshot(true);
    let mut cases = Vec::new();
    for op in api::OPERATIONS {
        let (sent, by, status, error) = request(op.id, &w.victim, &Names::default())
            .unwrap_or_else(|| panic!("{} has no case: add one to `request`", op.id));
        assert_eq!(sent.method, op.method, "{}", op.id);
        let path = sent.path.split('?').next().unwrap();
        assert!(api::covers(op, path), "{} is not at {path}", op.id);
        assert_eq!(by == By::Caller, op.area == "cache", "{}", op.id);
        cases.push((op.id, sent, status, error, attack(op.id, &w.victim)));
    }

    let mut reached = Vec::new();
    for (id, _, _, _, attack) in &cases {
        let Some((asked, missing, ids)) = attack else {
            continue; // `lists_and_store_calls_are_about_the_callers_own_organization`
        };
        let (said, none) = (w.attacker.send(asked), w.attacker.send(missing));
        if (said.status, said.json()["error"].as_str()) != (404, Some("not_found")) {
            let body: String = said.body.chars().take(160).collect();
            reached.push(format!("{id}: {} {body}", said.status));
        }
        if !reached.is_empty() {
            continue; // The test has failed. The rest of the pass only names what else is reached.
        }
        w.same_as_missing(id, (&ids.0, &ids.1), (asked, &said), (missing, &none));
        w.unchanged(&before, true, id);
    }
    assert!(
        reached.is_empty(),
        "the attacker reached:\n{}",
        reached.join("\n")
    );

    let mut other = Vec::new();
    for (id, sent, status, error, _) in &cases {
        let said = w.victim.send(sent);
        if (said.status, said.json()["error"].as_str().unwrap_or("")) != (*status, *error) {
            other.push(format!("{id}: {} {}", said.status, said.body));
        }
    }
    assert!(other.is_empty(), "the owner's own:\n{}", other.join("\n"));
    // The owner's commands were real ones, so the snapshot sees what the attacker's would have done.
    let after = w.snapshot(true);
    for name in [
        "git refs",
        "tickets",
        "queue",
        "workflows",
        "pages",
        "pages/entries",
        "audit rows",
    ] {
        assert_ne!(before[name], after[name], "{name}");
    }

    for (id, _, _, _, attack) in &cases {
        if let Some((asked, missing, ids)) = attack {
            let (said, none) = (w.attacker.send(asked), w.attacker.send(missing));
            hidden(id, &said);
            w.same_as_missing(id, (&ids.0, &ids.1), (asked, &said), (missing, &none));
        }
    }
    // The log says of nobody but the victim's own agent and Platform itself that they did anything there.
    let (attacker, tenant, project) = (
        &w.attacker.who.agent,
        &w.victim.who.tenant,
        &w.victim.project,
    );
    let rows = w
        .server
        .db
        .query(
            "select a::text from audit_log a where result = 'allowed' and actor_id like '%' || $1
               and (a::text like '%' || $2 || '%' or a::text like '%' || $3 || '%')",
            &[Some(attacker), Some(tenant), Some(project)],
        )
        .unwrap();
    assert_eq!(rows.rows, Vec::<Vec<Option<String>>>::new());
}

/// Criterion 3.
#[test]
fn a_ci_run_of_another_organization_is_never_read_cancelled_or_filed() {
    let mut w = World::start("runs");
    // With check selection on, the run has a stored trace. It waits until this test lets it end.
    let go = w.server.dir.0.join("go");
    let v = &w.victim;
    v.command(
        "ci/selection",
        json!({ "prototype_select_checks": true }),
        200,
    );
    let wait = v.register(
        "wait",
        &format!("while ! test -e {}; do sleep 0.1; done", go.display()),
    );
    let run = v.file(&v.trunk, &wait);
    wait_for("the run to start", || match v.status(&run).as_str() {
        "running" => Ok(()),
        other => Err(other.to_string()),
    });

    let runs_of = |w: &mut World| {
        let tenant = w.victim.who.tenant.clone();
        w.server
            .db
            .query(
                "select request_id::text, status, idempotency_key from service_requests
                 where tenant_id = $1::uuid order by 1",
                &[Some(&tenant)],
            )
            .unwrap()
            .rows
    };
    let before = runs_of(&mut w);
    let none = nobody();
    let cancel = |id: &str| post(format!("/v1/requests/{id}/cancel"), json!({}));
    let asked = w.attacker.send(&cancel(&run));
    hidden("cancel", &asked);
    let missing = w.attacker.send(&cancel(&none));
    w.same_as_missing(
        "cancel",
        (&run, &none),
        (&cancel(&run), &asked),
        (&cancel(&none), &missing),
    );
    assert_eq!(runs_of(&mut w), before);
    assert_eq!(w.victim.status(&run), "running");

    // A run on the victim's project: by its repository, its commit and its workflow, under the key of a run it has.
    let taken = before[0][2].clone().unwrap();
    let file = |repository: &str| {
        let body = json!({ "repository": repository, "commit_sha": w.victim.trunk, "operation": "test",
            "workflow_version": w.victim.other });
        let url = format!("{}/v1/ci/runs", w.attacker.origin);
        let key = Some(taken.as_str()).filter(|k| !k.starts_with("system:"));
        let key = key.unwrap_or("a-key-of-nobody");
        call(&url, "POST", &w.attacker.who.token, Some(key), Some(&body))
    };
    let (asked, missing) = (file(&w.victim.repository), file("nobodys-repo"));
    hidden("file", &asked);
    assert_eq!((asked.status, &asked.body), (missing.status, &missing.body));
    assert_eq!(runs_of(&mut w), before);

    // It ends as it would have. Its owner reads its log, its trace, its receipt and its artifacts.
    std::fs::write(&go, "").unwrap();
    w.victim.green(&run);
    let owner = |path: &str| w.victim.send(&get(format!("/v1/requests/{run}{path}")));
    let results = owner("/results").ok(200);
    let artifact = results["artifacts"][0]["name"].as_str().unwrap();
    let artifact = format!("/artifacts/{artifact}");
    let paths = [
        "",
        "/logs",
        "/results",
        artifact.as_str(),
        "/dispatch",
        "/snapshot",
        "/snapshot/files/.forgectl/gate.yaml",
    ];
    for path in paths {
        assert_eq!(owner(path).status, 200, "{path}: {}", owner(path).body);
    }
    assert!(
        owner("/logs").body.contains("quokka-log-of-wait"),
        "{}",
        owner("/logs").body
    );
    let doc = owner("").ok(200);
    let trace = doc["ci"]["selection"]["trace_digest"]
        .as_str()
        .unwrap()
        .to_string();
    let receipt = doc["ci"]["receipt"]["digest"].as_str();
    let receipt = receipt.unwrap_or_else(|| panic!("{doc}")).to_string();

    for path in paths {
        let (asked, missing) = (
            get(format!("/v1/requests/{run}{path}")),
            get(format!("/v1/requests/{none}{path}")),
        );
        let (said, gone) = (w.attacker.send(&asked), w.attacker.send(&missing));
        hidden(path, &said);
        w.same_as_missing(path, (&run, &none), (&asked, &said), (&missing, &gone));
        for part in [&trace, &receipt] {
            assert!(!said.body.contains(part.as_str()), "{path}: {}", said.body);
        }
    }
    // The digest of an artifact opens nothing either.
    let digest = results["artifacts"][0]["sha256"].as_str().unwrap();
    let asked = get(format!("/v1/artifacts/by-digest/{digest}"));
    let missing = get(format!("/v1/artifacts/by-digest/{}", &nowhere()[7..]));
    let (said, gone) = (w.attacker.send(&asked), w.attacker.send(&missing));
    assert_eq!((said.status, &said.body), (gone.status, &gone.body));
    assert_eq!(said.status, 403, "{}", said.body);
    // The attacker's own runs are listed with none of the victim's.
    let mine = get(format!("/v1/ci/runs?project_id={}", w.attacker.project));
    let said = w.attacker.send(&mine);
    assert!(said.body.contains(&w.attacker.run), "{}", said.body);
    assert!(!said.body.contains(&run), "{}", said.body);
    w.no_leak("the attacker's runs", &mine, &said);
}

/// Criterion 4.
#[test]
fn a_browser_of_another_organization_reads_no_page_and_no_list() {
    const HTML: &str = "text/html";
    let mut w = World::start("browser");
    let before = w.snapshot(true);
    let none = nobody();
    // Every page, and each thing a page's address may name.
    let pages = |o: &Org| {
        let (branch, repository) = (o.branch("edit"), &o.repository);
        vec![
            "code".to_string(),
            format!("code?repository={repository}&branch={branch}"),
            "ci".to_string(),
            format!("ci?after={}", o.candidate_run),
            "tickets".to_string(),
            "queue".to_string(),
            "board".to_string(),
            format!("board?version={}", o.old_page),
            format!("tickets/{}", o.name("ready")),
        ]
    };
    for page in pages(&w.victim) {
        let asked = get(format!("/projects/{}/{page}", w.victim.project));
        let missing = get(format!("/projects/{none}/{page}"));
        let own = w.victim.browse(&asked, HTML);
        assert_eq!(own.status, 200, "{page}: {}", own.body);
        assert!(own.body.contains(VICTIM), "{page}: {}", own.body);
        let (said, gone) = (
            w.attacker.browse(&asked, HTML),
            w.attacker.browse(&missing, HTML),
        );
        assert_eq!(
            (said.status, said.body.as_str()),
            (404, "not found"),
            "{page}"
        );
        w.same_as_missing(
            &page,
            (&w.victim.project, &none),
            (&asked, &said),
            (&missing, &gone),
        );
    }
    for page in pages(&w.attacker) {
        let own = get(format!("/projects/{}/{page}", w.attacker.project));
        let said = w.attacker.browse(&own, HTML);
        assert_eq!(said.status, 200, "{page}: {}", said.body);
        w.no_leak(&page, &own, &said);
    }
    // The attacker's own project with a thing of the victim's. Each pair is the address, and the same one of nobody.
    for (page, of, nobodys) in [
        (
            "code?repository=",
            w.victim.repository.clone(),
            "nobodys-repo".to_string(),
        ),
        (
            "code?branch=",
            w.victim.branch("edit"),
            "nobodys-branch".into(),
        ),
        (
            "code?commits_after=",
            w.victim.trunk.clone(),
            "7".repeat(40),
        ),
        ("ci?after=", w.victim.run.clone(), nobody()),
        ("board?version=", w.victim.live_page.clone(), nowhere()),
        ("tickets/", w.victim.name("ready"), "nobodys-ready".into()),
    ] {
        let at = |id: &str| get(format!("/projects/{}/{page}{id}", w.attacker.project));
        let (asked, missing) = (at(&of), at(&nobodys));
        let (said, gone) = (
            w.attacker.browse(&asked, HTML),
            w.attacker.browse(&missing, HTML),
        );
        w.same_as_missing(page, (&of, &nobodys), (&asked, &said), (&missing, &gone));
    }

    // Its reads of the API.
    let mut read = 0;
    for op in api::OPERATIONS {
        if op.effect != Effect::Read || op.standing == Standing::Exists {
            continue;
        }
        let Some((asked, missing, ids)) = attack(op.id, &w.victim) else {
            continue; // `lists_and_store_calls_are_about_the_callers_own_organization`
        };
        let own = w.victim.browse(&asked, "application/json");
        assert_eq!(own.status, 200, "{}: {}", op.id, own.body);
        let said = w.attacker.browse(&asked, "application/json");
        let gone = w.attacker.browse(&missing, "application/json");
        hidden(op.id, &said);
        w.same_as_missing(op.id, (&ids.0, &ids.1), (&asked, &said), (&missing, &gone));
        read += 1;
    }
    assert!(read > 15, "{read}");
    w.unchanged(&before, true, "the browser's reads");
}

/// Criterion 5.
#[test]
fn lists_and_store_calls_are_about_the_callers_own_organization() {
    let mut w = World::start("lists");
    let before = w.snapshot(true);
    // The two stores differ in every figure that tells them apart.
    let (ours, theirs) = (w.attacker.cache(), w.victim.cache());
    assert_eq!(
        (&ours["budget_bytes"], &theirs["budget_bytes"]),
        (&json!(222_222_222), &json!(111_111_111))
    );
    let commits = |cache: &Value| -> Vec<String> {
        let jobs = cache["jobs"].as_array().unwrap();
        jobs.iter()
            .map(|j| j["commit"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(commits(&ours).contains(&w.attacker.trunk), "{ours}");
    assert!(commits(&theirs).contains(&w.victim.trunk), "{theirs}");

    for path in [
        "/v1/cache",
        "/v1/projects",
        "/v1/projects?with=next",
        "/v1/me",
        "/v1/billing/ledger",
        "/v1/catalog",
    ] {
        let list = get(path.to_string());
        let said = w.attacker.send(&list);
        assert_eq!(said.status, 200, "{path}: {}", said.body);
        w.no_leak(path, &list, &said);
    }
    for path in ["/v1/cache", "/v1/catalog"] {
        let list = get(path.to_string());
        let said = w.attacker.browse(&list, "application/json");
        assert_eq!(said.status, 200, "{path}: {}", said.body);
        w.no_leak(path, &list, &said);
    }

    let set = post("/v1/cache/budget".into(), json!({ "bytes": 4_444 }));
    w.attacker.send(&set).ok(200);
    assert_eq!(w.attacker.cache()["budget_bytes"], 4_444);
    assert_eq!(w.victim.cache()["budget_bytes"], 111_111_111);
    w.unchanged(&before, true, "the attacker's budget");
    // No field of the call names another organization.
    let named = post(
        "/v1/cache/budget".into(),
        json!({ "bytes": 5_555, "tenant_id": w.victim.who.tenant }),
    );
    assert_eq!(w.attacker.send(&named).status, 400);
    w.unchanged(&before, true, "a budget that names a tenant");
    assert_eq!(w.attacker.cache()["budget_bytes"], 4_444);
}

/// Criterion 6.
#[test]
fn the_attackers_own_project_with_an_id_of_the_victims_reaches_nothing() {
    let mut w = World::start("mixed");
    let before = w.snapshot(true);
    // Its own log keeps a row for each command it asks for, refused or not.
    let mut mine = w.snapshot(false);
    mine.remove("audit rows");
    let (v, a) = (&w.victim, &w.attacker);
    let own = |path: String| format!("/v1/projects/{}/{path}", a.project);
    let mut cases: Vec<(String, Request, Request, String, String)> = Vec::new();

    // Every operation of a ticket, with the victim's ticket and with nobody's. The body is the one that fits the
    // victim's ticket now.
    let mut of_a_ticket = 0;
    for op in api::OPERATIONS {
        let asked = Names {
            project: Some(a.project.clone()),
            ..Names::default()
        };
        let (asked, by, ..) = request(op.id, v, &asked).unwrap();
        let names_a_ticket = op.path.contains(":ticket") || op.id == "queue.enter";
        if by != By::Project || !names_a_ticket {
            continue;
        }
        let of = TICKETS.iter().map(|t| v.name(t)).find(|t| {
            asked.path.split('/').any(|part| part == t)
                || asked
                    .body
                    .as_ref()
                    .is_some_and(|b| b["ticket"] == t.as_str())
        });
        let (of, nobodys) = (of.unwrap(), "nobodys-ticket".to_string());
        let missing = Names {
            project: Some(a.project.clone()),
            ticket: Some(nobodys.clone()),
            ..Names::default()
        };
        let missing = request(op.id, v, &missing).unwrap().0;
        cases.push((op.id.to_string(), asked, missing, of, nobodys));
        of_a_ticket += 1;
    }
    assert!(of_a_ticket >= 17, "{of_a_ticket}");

    let mut pair = |what: &str, of: &str, nobodys: &str, make: &dyn Fn(&str) -> Request| {
        cases.push((
            what.into(),
            make(of),
            make(nobodys),
            of.into(),
            nobodys.into(),
        ));
    };
    let (uuid, digest, oid) = (nobody(), nowhere(), "7".repeat(40));
    // A run.
    let landing = |candidate: &str, run: &str| {
        post(
            own(format!("queue/{}/land", a.name("ready"))),
            json!({ "candidate_oid": candidate, "request_id": run }),
        )
    };
    for run in [&v.candidate_run, &v.landed_run, &v.run] {
        pair("queue.land by a run of the victim", run, &uuid, &|id| {
            landing(&a.candidate, id)
        });
        pair("ci.runs after a run of the victim", run, &uuid, &|id| {
            get(format!("/v1/ci/runs?project_id={}&after={id}", a.project))
        });
    }
    // A commit.
    pair(
        "queue.land of the victim's candidate",
        &v.candidate,
        &oid,
        &|id| landing(id, &a.candidate_run),
    );
    pair(
        "queue.finish_landing of the victim's landing",
        &v.trunk,
        &oid,
        &|id| {
            post(
                own(format!("queue/{}/finish-landing", a.name("land"))),
                json!({ "candidate_oid": id }),
            )
        },
    );
    pair(
        "queue.enter at a commit of the victim",
        &v.trunk,
        &oid,
        &|id| {
            post(
                own("queue".into()),
                json!({ "ticket": a.name("enter"), "head_oid": id }),
            )
        },
    );
    pair(
        "ci.submit of a commit of the victim",
        &v.trunk,
        &oid,
        &|id| {
            post(
                "/v1/ci/runs".into(),
                json!({ "repository": a.repository, "commit_sha": id, "operation": "test",
                "workflow_version": a.other }),
            )
        },
    );
    // A workflow.
    for version in [&v.landing, &v.other] {
        pair("workflows.read", version, &digest, &|id| {
            get(own(format!("workflows/{id}")))
        });
        pair("workflows.list after", version, &digest, &|id| {
            get(own(format!("workflows?after={id}")))
        });
        pair("queue.set_landing_workflow", version, &digest, &|id| {
            post(
                own("queue/landing-workflow".into()),
                json!({ "workflow_version": id }),
            )
        });
        pair(
            "ci.submit of a workflow of the victim",
            version,
            &digest,
            &|id| {
                post(
                    "/v1/ci/runs".into(),
                    json!({ "repository": a.repository, "commit_sha": a.trunk, "operation": "test",
                    "workflow_version": id }),
                )
            },
        );
    }
    // A page document and an entry.
    for page in [&v.live_page, &v.old_page] {
        pair("pages.version", page, &digest, &|id| {
            get(own(format!("pages/versions/{id}")))
        });
        pair("pages.versions after", page, &digest, &|id| {
            get(own(format!("pages/versions?after={id}")))
        });
        pair("pages.publish", page, &digest, &|id| {
            post(
                own("pages/live".into()),
                json!({ "digest": id, "expect_live": a.live_page }),
            )
        });
        pair("pages.publish from", page, &digest, &|id| {
            post(
                own("pages/live".into()),
                json!({ "digest": a.old_page, "expect_live": id }),
            )
        });
    }
    pair("pages.entries after", &v.entry, "nobodys-entry", &|id| {
        get(own(format!("pages/entries?after={id}")))
    });
    // A branch, a repository, and the cursors that are names. A cursor of tickets is a place in the alphabet, so
    // nobody's is a neighbor of the victim's.
    pair(
        "tickets.open of a branch of the victim",
        &v.branch("new"),
        "nobodys-branch",
        &|id| {
            post(
                own("tickets".into()),
                json!({ "ticket": a.name("new"), "branch": id, "fields": {
                "problem": a.name("problem"), "criteria": a.name("criterion") } }),
            )
        },
    );
    let (ticket, neighbor) = (v.name("ready"), v.name("readz").replace(VICTIM, "quokkz"));
    for list in ["tickets", "queue", "queue/questions"] {
        pair(&format!("{list} after"), &ticket, &neighbor, &|id| {
            get(own(format!("{list}?after={id}")))
        });
    }
    let code = |owner: &str, name: &str| get(format!("/v1/repos/{owner}/{name}/branches"));
    pair(
        "the attacker's organization, the victim's repository",
        &v.repository,
        "nobodys-repo",
        &|id| code(&a.who.tenant, id),
    );
    pair(
        "the victim's organization, the attacker's repository",
        &v.who.tenant,
        &uuid,
        &|id| code(id, &a.repository),
    );
    for (list, of, nobodys) in [
        (
            "branches?after=",
            v.branch("edit"),
            "quokkz-branch-edit".to_string(),
        ),
        ("branches/main/commits?after=", v.trunk.clone(), oid.clone()),
        (
            "branches/main/commits?after=",
            v.trunk[..12].to_string(),
            oid[..12].to_string(),
        ),
    ] {
        pair(list, &of, &nobodys, &|id| {
            get(format!(
                "/v1/repos/{}/{}/{list}{id}",
                a.who.tenant, a.repository
            ))
        });
    }
    // The answer to the attacker's own question, by a blob that only the victim's repository holds.
    pair("queue.answer", &v.blob, &oid, &|id| {
        post(
            own(format!("queue/questions/{}/answer", a.name("conflict"))),
            json!({ "term": a.term, "resolution_blob": id }),
        )
    });

    for (what, asked, missing, of, nobodys) in &cases {
        let (said, gone) = (w.attacker.send(asked), w.attacker.send(missing));
        w.same_as_missing(what, (of, nobodys), (asked, &said), (missing, &gone));
        assert!(
            asked.method == "GET" || said.status >= 400,
            "{what}: {}",
            said.body
        );
        w.unchanged(&before, true, what);
    }
    let mut now = w.snapshot(false);
    now.remove("audit rows");
    assert_eq!(mine, now, "the mixed requests changed the attacker's own");

    // The control: the attacker's own ids in the same requests do what they say.
    let a = &w.attacker;
    let land = post(
        a.at(&format!("queue/{}/land", a.name("ready"))),
        a.land_body(),
    );
    a.send(&land).ok(200);
    assert_eq!(a.head("main"), a.candidate);
    w.unchanged(&before, true, "the attacker's own landing");
}
