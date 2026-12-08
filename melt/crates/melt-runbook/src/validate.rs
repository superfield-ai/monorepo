//! `melt runbook validate` (design: docs/design/runbooks.md, "What `melt runbook validate` refuses").
//!
//! Every problem is reported, not just the first, so an author fixes a file in one pass. The rules that make the
//! dev, then ci, then stage, then prod promotion chain a rule instead of a habit live here: a runbook that skips an
//! environment, names a host, carries an inline secret, or drops a step of its kind's catalog does not validate.
//! The kind comes from the runbook's name (`catalog::RunbookKind::of_runbook`). Only an upgrade or an operation may touch prod.

use crate::catalog::{self, ControlStep, RequiredStep, RunbookKind};
use crate::cmd::split_command;
use crate::model::{Env, Flow, Kind, Step};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub step: Option<String>,
    pub message: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.step {
            Some(s) => write!(f, "step {s}: {}", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

const META_KEYS: &[&str] = &[
    "MELT_STEP_KIND",
    "MELT_CMD",
    "MELT_DEPENDS_ON",
    "MELT_TTL_HOURS",
    "MELT_ARTIFACTS",
    "MELT_RETRY",
    "MELT_TARGET",
];
const MAX_STEPS: usize = 200;

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not a valid runbook file: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// Read a runbook. Unknown fields are refused, so a file that parses here is valid workctl flow input.
pub fn parse(text: &str) -> Result<Flow, ParseError> {
    serde_saphyr::from_str::<Flow>(text).map_err(|e| ParseError(e.to_string()))
}

/// Parse and validate in one step.
pub fn check(text: &str) -> Result<Flow, Vec<Violation>> {
    let flow = parse(text).map_err(|e| {
        vec![Violation {
            step: None,
            message: e.to_string(),
        }]
    })?;
    let problems = validate(&flow);
    if problems.is_empty() {
        Ok(flow)
    } else {
        Err(problems)
    }
}

fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `<env>:<name>`, and the environment must be one of the four.
fn split_id(id: &str) -> Option<(Env, &str)> {
    let (e, name) = id.split_once(':')?;
    Some((Env::parse(e)?, name)).filter(|(_, n)| is_ident(n))
}

fn looks_like_a_secret(key: &str, value: &str) -> bool {
    let k = key.to_ascii_uppercase();
    let named = [
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "TOKEN",
        "PRIVATE",
        "CREDENTIAL",
        "API_KEY",
        "APIKEY",
    ]
    .iter()
    .any(|w| k.contains(w));
    let shaped = value.contains("-----BEGIN")
        || value.to_ascii_lowercase().contains("bearer ")
        || value.starts_with("ghp_")
        || value.starts_with("github_pat_")
        || value.starts_with("sk-")
        || (value.starts_with("AKIA") && value.len() == 20);
    (named && !value.is_empty())
        || shaped
        || (key == "MELT_CMD" && command_has_inline_secret(value))
}

/// The `git clone`, `git fetch`, `git pull`, or `git checkout` a command runs, if any. It reads
/// every word of the command, including the words inside a `sh -c` string, and skips git's own
/// options (`git -C dir clone`). It checks every `git` in the command, not only the first.
fn git_source_command(command: &str) -> Option<&'static str> {
    let words = split_command(command).ok()?;
    let tokens: Vec<&str> = words
        .iter()
        .flat_map(|w| {
            w.split(|c: char| {
                c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '\'' | '"')
            })
        })
        .filter(|t| !t.is_empty())
        .collect();
    for (i, token) in tokens.iter().enumerate() {
        if token.rsplit('/').next() != Some("git") {
            continue;
        }
        let mut rest = tokens[i + 1..].iter();
        while let Some(next) = rest.next() {
            if matches!(
                *next,
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
            ) {
                rest.next();
                continue;
            }
            if next.starts_with('-') {
                continue;
            }
            match *next {
                "clone" => return Some("clone"),
                "fetch" => return Some("fetch"),
                "pull" => return Some("pull"),
                "checkout" => return Some("checkout"),
                _ => break,
            }
        }
    }
    None
}

fn command_has_inline_secret(command: &str) -> bool {
    let Ok(words) = split_command(command) else {
        return false;
    };
    words.iter().any(|word| {
        let lower = word.to_ascii_lowercase();
        [
            "password",
            "passwd",
            "token",
            "secret",
            "credential",
            "api-key",
            "api_key",
        ]
        .iter()
        .any(|name| {
            lower == format!("--{name}")
                || lower.starts_with(&format!("--{name}="))
                || lower.starts_with(&format!("{name}="))
        })
    })
}

fn valid_repo_glob(entry: &str) -> bool {
    let Some((repo, glob)) = entry.split_once(':') else {
        return false;
    };
    !repo.is_empty()
        && repo
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        && !glob.is_empty()
        && !glob.starts_with('/')
        && !glob.contains("..")
        && !glob.contains(' ')
}

struct Ctx<'a> {
    out: Vec<Violation>,
    step: Option<&'a str>,
}

impl Ctx<'_> {
    fn bad(&mut self, message: impl Into<String>) {
        self.out.push(Violation {
            step: self.step.map(String::from),
            message: message.into(),
        });
    }
}

fn env_of(step: &Step) -> Vec<Env> {
    step.runs_on
        .iter()
        .filter_map(|l| l.strip_prefix("env:"))
        .filter_map(Env::parse)
        .collect()
}

fn check_labels(ctx: &mut Ctx<'_>, step: &Step) -> Option<Env> {
    for label in &step.runs_on {
        let ok = matches!(label.as_str(), "role:cutover")
            || label
                .strip_prefix("env:")
                .is_some_and(|e| Env::parse(e).is_some());
        if !ok {
            ctx.bad(format!("runs-on label {label:?} is not allowed. Use env:dev, env:ci, env:stage, env:prod, and role:cutover. Never a host name"));
        }
    }
    let env_labels = step
        .runs_on
        .iter()
        .filter(|l| l.starts_with("env:"))
        .count();
    if env_labels != 1 {
        ctx.bad("runs-on needs exactly one env: label");
        return None;
    }
    // If that one label is not dev, ci, stage, or prod it was already reported above.
    let env = env_of(step).first().copied()?;
    let cutover = step.runs_on.iter().any(|l| l == "role:cutover");
    if cutover && env != Env::Prod {
        ctx.bad("role:cutover is only for env:prod steps");
    }
    if cutover && step.secrets.is_empty() {
        ctx.bad("a role:cutover step must name the secret it uses in secrets, so it never carries one inline");
    }
    if cutover != step.capabilities.iter().any(|c| c == "cutover") {
        ctx.bad("the cutover capability and the role:cutover label go together");
    }
    Some(env)
}

fn check_meta(ctx: &mut Ctx<'_>, step: &Step, receipt_cap: Option<u32>) -> Option<Kind> {
    for (k, v) in &step.env {
        if k.starts_with("MELT_") && !META_KEYS.contains(&k.as_str()) {
            ctx.bad(format!("unknown melt setting {k}"));
        }
        if !k.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
            || !k
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            ctx.bad(format!("env key {k:?} must be UPPER_SNAKE_CASE"));
        }
        if looks_like_a_secret(k, v) {
            ctx.bad(format!(
                "env {k} looks like a secret. Secrets go in the secrets list, never inline"
            ));
        }
    }
    let Some(kind) = step.env.get("MELT_STEP_KIND").and_then(|s| Kind::parse(s)) else {
        ctx.bad("MELT_STEP_KIND must be check, receipt, run, or gate");
        return None;
    };
    let cmd = step.env.get("MELT_CMD").map(String::as_str).unwrap_or("");
    match kind {
        Kind::Gate if !cmd.is_empty() => ctx.bad("a gate has no MELT_CMD. It waits for a person"),
        Kind::Check | Kind::Receipt | Kind::Run if cmd.trim().is_empty() => {
            ctx.bad(format!("a {} step needs MELT_CMD", kind.name()))
        }
        _ => {}
    }
    if kind != Kind::Gate && !cmd.trim().is_empty() {
        match split_command(cmd) {
            Err(error) => ctx.bad(format!("MELT_CMD is invalid: {}", error.0)),
            Ok(words) => {
                let program = words[0].rsplit('/').next().unwrap_or("");
                if matches!(program, "ssh" | "scp" | "sftp") {
                    ctx.bad("MELT_CMD may not call ssh itself. Set MELT_TARGET: host, and the node's configuration names the host and the identity");
                }
            }
        }
    }
    match step.env.get("MELT_TARGET").map(String::as_str) {
        None | Some("runner") => {}
        Some("host") if kind == Kind::Gate => {
            ctx.bad("a gate waits for a person. It has no MELT_TARGET")
        }
        Some("host") => {
            if let Some(sub) = git_source_command(cmd) {
                ctx.bad(format!("a host step may not run git {sub}. A host holds no source code and no repository clone (ENV-P-007). Copy a release artifact there by digest instead"));
            }
        }
        Some(other) => ctx.bad(format!("MELT_TARGET must be runner or host, not {other:?}")),
    }
    if kind == Kind::Receipt {
        if step
            .env
            .get("MELT_ARTIFACTS")
            .is_some_and(|paths| paths.chars().any(|c| matches!(c, '$' | '<' | '>')))
        {
            ctx.bad("MELT_ARTIFACTS must contain concrete paths, not variable or angle-bracket placeholders");
        }
        match step.env.get("MELT_DEPENDS_ON") {
            Some(d) if !d.trim().is_empty() && d.split_whitespace().all(valid_repo_glob) => {}
            _ => ctx.bad("a receipt step needs MELT_DEPENDS_ON: space-separated repo:glob entries with no absolute paths and no .."),
        }
        let cap = receipt_cap.unwrap_or(720);
        match step
            .env
            .get("MELT_TTL_HOURS")
            .and_then(|t| t.parse::<u32>().ok())
        {
            Some(h) if (1..=cap).contains(&h) => {}
            _ => ctx.bad(format!(
                "a receipt step needs MELT_TTL_HOURS from 1 to {cap}"
            )),
        }
    } else {
        for k in ["MELT_DEPENDS_ON", "MELT_TTL_HOURS", "MELT_ARTIFACTS"] {
            if step.env.contains_key(k) {
                ctx.bad(format!("{k} is only for receipt steps"));
            }
        }
    }
    if let Some(r) = step.env.get("MELT_RETRY") {
        if kind != Kind::Check {
            ctx.bad("MELT_RETRY is only for check steps");
        } else if !matches!(r.parse::<u32>(), Ok(1..=5)) {
            ctx.bad("MELT_RETRY must be 1 to 5");
        }
    }
    Some(kind)
}

fn check_run_line(ctx: &mut Ctx<'_>, step: &Step, kind: Kind) {
    let want = if kind == Kind::Gate {
        format!("melt runbook gate {}", step.id)
    } else {
        format!("melt runbook step {}", step.id)
    };
    if step.run != [want.clone()] {
        ctx.bad(format!(
            "run must be exactly [{want:?}], so the file and the commands cannot drift apart"
        ));
    }
}

/// Every step id each step needs, transitively. `None` if the graph has a cycle.
pub(crate) fn closures(flow: &Flow) -> Option<HashMap<String, BTreeSet<String>>> {
    let by_id: HashMap<&str, &Step> = flow.steps.iter().map(|s| (s.id.as_str(), s)).collect();
    fn visit(
        id: &str,
        by_id: &HashMap<&str, &Step>,
        memo: &mut HashMap<String, BTreeSet<String>>,
        stack: &mut Vec<String>,
    ) -> bool {
        if memo.contains_key(id) {
            return true;
        }
        if stack.iter().any(|s| s == id) {
            return false;
        }
        stack.push(id.to_string());
        let mut all = BTreeSet::new();
        if let Some(step) = by_id.get(id) {
            for n in &step.needs {
                if !by_id.contains_key(n.as_str()) {
                    continue;
                }
                if !visit(n, by_id, memo, stack) {
                    return false;
                }
                all.insert(n.clone());
                all.extend(memo[n].iter().cloned());
            }
        }
        stack.pop();
        memo.insert(id.to_string(), all);
        true
    }
    let mut memo = HashMap::new();
    for s in &flow.steps {
        if !visit(&s.id, &by_id, &mut memo, &mut Vec::new()) {
            return None;
        }
    }
    Some(memo)
}

pub fn validate(flow: &Flow) -> Vec<Violation> {
    let mut all = Vec::new();
    let mut top = Ctx {
        out: Vec::new(),
        step: None,
    };
    if flow.name.is_empty()
        || flow.name.len() > 128
        || !flow
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        top.bad("name must be 1 to 128 characters of letters, digits, . _ and -");
    }
    if flow.steps.is_empty() || flow.steps.len() > MAX_STEPS {
        top.bad(format!("a runbook needs between 1 and {MAX_STEPS} steps"));
    }
    // The kind decides the catalog. A single-environment kind targets the one environment its steps name.
    let runbook_kind = RunbookKind::of_runbook(&flow.name);
    let envs: BTreeSet<Env> = flow.steps.iter().flat_map(env_of).collect();
    let required: Vec<RequiredStep> = if runbook_kind == RunbookKind::Upgrade {
        catalog::required_steps(runbook_kind, Env::Ci)
    } else {
        if envs.len() > 1 {
            top.bad(format!(
                "a {} runbook runs in one environment, but its steps name {}",
                runbook_kind.name(),
                envs.iter().map(|e| e.name()).collect::<Vec<_>>().join(", ")
            ));
        }
        if envs.contains(&Env::Prod) && !runbook_kind.may_touch_production() {
            top.bad(format!(
                "a {} runbook may not touch prod. Only an upgrade or an operation may",
                runbook_kind.name()
            ));
        }
        match envs.iter().next() {
            Some(&env)
                if envs.len() == 1 && (env != Env::Prod || runbook_kind.may_touch_production()) =>
            {
                catalog::required_steps(runbook_kind, env)
            }
            _ => Vec::new(),
        }
    };
    let caps: HashMap<&str, u32> = required
        .iter()
        .filter_map(|r| r.max_receipt_hours.map(|h| (r.id.as_str(), h)))
        .collect();
    all.append(&mut top.out);

    let mut seen = BTreeSet::new();
    let mut step_env: BTreeMap<&str, Env> = BTreeMap::new();
    let mut step_kind: BTreeMap<&str, Kind> = BTreeMap::new();
    for step in &flow.steps {
        let mut ctx = Ctx {
            out: Vec::new(),
            step: Some(&step.id),
        };
        if !seen.insert(step.id.as_str()) {
            ctx.bad("duplicate step id");
        }
        let id_env = match split_id(&step.id) {
            Some((e, _)) => Some(e),
            None => {
                ctx.bad("step ids look like <env>:<name>, with env dev, ci, stage, or prod and a lowercase-and-dashes name");
                None
            }
        };
        let label_env = check_labels(&mut ctx, step);
        if let (Some(a), Some(b)) = (id_env, label_env) {
            if a != b {
                ctx.bad(format!(
                    "the id says {} but runs-on says {}",
                    a.name(),
                    b.name()
                ));
            }
        }
        let kind = check_meta(&mut ctx, step, caps.get(step.id.as_str()).copied());
        if let Some(k) = kind {
            check_run_line(&mut ctx, step, k);
            step_kind.insert(&step.id, k);
        }
        if let Some(e) = id_env.or(label_env) {
            step_env.insert(&step.id, e);
        }
        for s in &step.secrets {
            if !s
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                || s.is_empty()
            {
                ctx.bad(format!(
                    "secret name {s:?} must be lowercase letters, digits, and dashes"
                ));
            }
        }
        if step
            .timeout_minutes
            .is_some_and(|t| !(1..=1440).contains(&t))
        {
            ctx.bad("timeout_minutes must be 1 to 1440");
        }
        // The one conditional step: eager rollback, and only on failure.
        match (step.id.as_str(), step.if_condition.as_deref()) {
            ("prod:rollback-eager", Some("failure()")) => {}
            ("prod:rollback-eager", _) => ctx.bad("prod:rollback-eager must have if: failure()"),
            (_, Some(_)) => ctx.bad("only prod:rollback-eager may have an if condition"),
            _ => {}
        }
        // Anything that changes production runs on the cutover role, catalog or not.
        if label_env == Some(Env::Prod)
            && kind == Some(Kind::Run)
            && !step.runs_on.iter().any(|l| l == "role:cutover")
        {
            ctx.bad("a production run step must use role:cutover");
        }
        let mut needs_seen = BTreeSet::new();
        for n in &step.needs {
            if n == &step.id {
                ctx.bad("a step cannot need itself");
            }
            if !needs_seen.insert(n) {
                ctx.bad(format!("needs lists {n} twice"));
            }
        }
        all.append(&mut ctx.out);
    }

    let ids: BTreeSet<&str> = flow.steps.iter().map(|s| s.id.as_str()).collect();
    for step in &flow.steps {
        for n in &step.needs {
            if !ids.contains(n.as_str()) {
                all.push(Violation {
                    step: Some(step.id.clone()),
                    message: format!("needs {n}, which is not a step in this file"),
                });
            }
        }
    }

    // Catalog: every fixed step of this kind present, in its environment, with its kind and role.
    for c in &required {
        match flow.steps.iter().find(|s| s.id == c.id) {
            None => all.push(Violation {
                step: None,
                message: format!("missing required step {}", c.id),
            }),
            Some(step) => {
                let mut ctx = Ctx {
                    out: Vec::new(),
                    step: Some(&step.id),
                };
                if step_kind.get(c.id.as_str()).is_some_and(|k| *k != c.kind) {
                    ctx.bad(format!("this step must be a {} step", c.kind.name()));
                }
                let cutover = step.runs_on.iter().any(|l| l == "role:cutover");
                if c.cutover != cutover {
                    ctx.bad(if c.cutover {
                        "this step must run on role:cutover"
                    } else {
                        "this step must not run on role:cutover"
                    });
                }
                if step_env.get(c.id.as_str()).is_some_and(|e| *e != c.env) {
                    ctx.bad(format!("this step belongs to {}", c.env.name()));
                }
                all.append(&mut ctx.out);
            }
        }
    }

    let Some(closure) = closures(flow) else {
        all.push(Violation {
            step: None,
            message: "needs form a cycle".into(),
        });
        return all;
    };

    // Every added production step of an upgrade runs after the fixed human cutover gate.
    // Otherwise a custom run step can bypass the catalog's ordering rules.
    for step in &flow.steps {
        if runbook_kind == RunbookKind::Upgrade
            && step_env.get(step.id.as_str()) == Some(&Env::Prod)
            && catalog::find(&step.id).is_none()
            && !closure[&step.id].contains(ControlStep::AuthorizeCutover.id())
        {
            all.push(Violation {
                step: Some(step.id.clone()),
                message: "added production steps must come after prod:authorize-cutover".into(),
            });
        }
    }

    if runbook_kind == RunbookKind::Operation {
        check_operation(flow, &step_env, &step_kind, &closure, &mut all);
    }

    // Catalog ordering inside an environment.
    for c in &required {
        let Some(have) = closure.get(&c.id) else {
            continue;
        };
        for a in &c.after {
            if ids.contains(a.as_str()) && !have.contains(a) {
                all.push(Violation {
                    step: Some(c.id.clone()),
                    message: format!("must come after {a}"),
                });
            }
        }
        if c.on_failure {
            let step = flow.steps.iter().find(|s| s.id == c.id);
            if step.is_some_and(|s| !s.needs.iter().any(|n| n == "prod:verify-postflight")) {
                all.push(Violation { step: Some(c.id.clone()), message: "must directly need prod:verify-postflight, the step whose failure it answers".into() });
            }
        }
    }

    // The promotion chain: each step of an environment comes after every step of the environment before it.
    for step in &flow.steps {
        let Some(&env) = step_env.get(step.id.as_str()) else {
            continue;
        };
        let Some(prev) = env.previous() else { continue };
        let have = &closure[&step.id];
        let missing: Vec<&str> = flow
            .steps
            .iter()
            .filter(|s| step_env.get(s.id.as_str()) == Some(&prev))
            .map(|s| s.id.as_str())
            .filter(|id| !have.contains(*id))
            .collect();
        if !missing.is_empty() {
            all.push(Violation {
                step: Some(step.id.clone()),
                message: format!(
                    "skips {}: it must come after every {} step, but not after {}",
                    prev.name(),
                    prev.name(),
                    missing.join(", ")
                ),
            });
        }
    }
    all
}

/// An operation: a gate a person approves, then the app's run steps, then a check. Every run step comes after the
/// gate and before the check. On prod every step that reaches the host comes after the gate too, so nothing touches a
/// production host before a person approved it.
fn check_operation(
    flow: &Flow,
    step_env: &BTreeMap<&str, Env>,
    step_kind: &BTreeMap<&str, Kind>,
    closure: &HashMap<String, BTreeSet<String>>,
    all: &mut Vec<Violation>,
) {
    // A mixed-environment operation was already refused. Without one environment there is no gate to order against.
    let envs: BTreeSet<Env> = step_env.values().copied().collect();
    let [env] = envs.into_iter().collect::<Vec<_>>()[..] else {
        return;
    };
    let gate = format!("{}:{}", env.name(), catalog::OPERATION_GATE);
    let check = format!("{}:{}", env.name(), catalog::OPERATION_CHECK);
    let runs: Vec<&Step> = flow
        .steps
        .iter()
        .filter(|s| step_kind.get(s.id.as_str()) == Some(&Kind::Run))
        .collect();
    if runs.is_empty() {
        all.push(Violation {
            step: None,
            message: format!("an operation needs at least one run step between {gate} and {check}"),
        });
    }
    let after_gate = |s: &Step| closure.get(&s.id).is_some_and(|c| c.contains(&gate));
    for s in &runs {
        if !after_gate(s) {
            all.push(Violation {
                step: Some(s.id.clone()),
                message: format!("an operation's run step must come after {gate}"),
            });
        }
        if closure.get(&check).is_some_and(|c| !c.contains(&s.id)) {
            all.push(Violation {
                step: Some(check.clone()),
                message: format!("must come after the run step {}", s.id),
            });
        }
    }
    if env == Env::Prod {
        for s in flow.steps.iter().filter(|s| s.on_host() && !after_gate(s)) {
            all.push(Violation {
                step: Some(s.id.clone()),
                message: format!(
                    "a prod step that reaches the host must come after {gate}, so a person approves first"
                ),
            });
        }
    }
}
