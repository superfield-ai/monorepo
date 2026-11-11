// agent_wire.rs — the native agent host frames of fastenv's version 1 wire protocol (feature
// `ctl-native-agent-host-wire`, fastenv side).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The native agent host frames, as implemented"
//   - ctl/docs/architecture.md, "The native agent sandbox" (the client, `native_agent_wire.rs`)
//
// Intent: give ctl's `NativeAgentHost` three reads on the authenticated channel: the declaration of the
//         vendor relay endpoint, the job's output and the descendant inventory of the job. A native agent
//         turn is a reply only when all three were observed, so each is its own frame.
// Approach: three queries `{protocol, query, scope, name?, token}`, the request family of `nest_inventory`.
//   - `agent_endpoint` answers `{name, class, hosts}` from the operator's relay table. It never answers
//     for a name the table does not declare, and it never lists a host a declaration does not carry.
//   - `agent_output` answers the job's captured output with its length and `sha256`, so a client can
//     refuse bytes that do not match. The bytes are the REDACTED public stream: the raw spool is only for
//     the monitor and no wire operation reads it. Output over `MAX_OUTPUT_BYTES`, output with a recorded
//     gap and output whose stream has not ended are each refused by name. Nothing is truncated.
//   - `agent_inventory` answers every pid in the job's cgroup and in every cgroup below it, read at call
//     time. A cgroup that cannot be read is an error, never an empty list. A cgroup that is gone is empty
//     only for an incarnation the journal records as `removed`.
//   - Every frame is scoped to the presenting principal. An incarnation of another principal is "no such
//     scope", the same as one that does not exist.
//   - A server not configured with `Config::agent` lists none of the three and refuses each by name.
// Status: advisory. Driven at fixture tier: cgroup files in a directory and a scripted source, no
//         containment. See the service-seam section for what ran and what did not.

use std::path::Path;

use serde_json::{json, Value};

use crate::backend::{IncarnationId, Lifecycle, Refusal, Scope};

/// The agent queries, in the order of the frames.
pub const AGENT_QUERIES: [&str; 3] = ["agent_endpoint", "agent_output", "agent_inventory"];
/// The most output one `agent_output` frame carries. It is hex on the wire (twice the size), and the whole
/// reply must fit the 1 MiB frame bound. Output over it is refused, never truncated.
pub const MAX_OUTPUT_BYTES: usize = 448 * 1024;
/// The deepest cgroup tree `agent_inventory` reads. A deeper tree is an error, never a short list.
pub const MAX_TREE_DEPTH: usize = 64;
/// The most pids one inventory lists. A larger one is an error, never a short list.
pub const MAX_PIDS: usize = 65_536;

pub fn is_agent_query(q: &str) -> bool {
    AGENT_QUERIES.contains(&q)
}

/// Switches that turn one protection off so a test can show it is load-bearing. Debug builds only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentDefeat {
    #[default]
    None,
    /// The inventory reads only the job's own cgroup and not the cgroups below it.
    LeafOnlyInventory,
    /// An absent cgroup is an empty inventory, whatever the journal says.
    AbsentIsEmpty,
}

/// Why a frame was not served.
#[derive(Debug)]
pub enum AgentFail {
    Refused(Refusal),
    /// "no such scope" is a `not_found`, as in the nesting frames.
    NotFound(String),
    Failed(String),
}

fn refuse(field: &str, reason: &str) -> AgentFail {
    AgentFail::Refused(Refusal::new(field, reason, Some(field)))
}

/// The output of one job, as the source holds it.
pub struct CapturedOutput {
    pub bytes: Vec<u8>,
    /// The capture ended and the stream was read to its end.
    pub complete: bool,
    /// The capture recorded a gap (a loss of bytes).
    pub gaps: bool,
}

/// What the server knows. The daemon implements it over the relay table, the journal, the cgroup tree and
/// the log pipeline. A test implements it with a script.
pub trait AgentSource {
    /// The class name and the CONNECT hosts of a declared endpoint.
    fn endpoint(&self, name: &str) -> Option<(String, Vec<String>)>;
    /// The newest incarnation of `scope` that belongs to `principal`.
    fn incarnation(&self, principal: &str, scope: &Scope) -> Option<(IncarnationId, Lifecycle)>;
    /// `None` when nothing is captured for the incarnation.
    fn output(&self, inc: &IncarnationId) -> Result<Option<CapturedOutput>, String>;
    /// Every pid under the incarnation, or why that cannot be said.
    fn descendants(&self, inc: &IncarnationId, lifecycle: Lifecycle) -> Result<Vec<u32>, String>;
}

fn scope_of(req: &Value) -> Result<Scope, AgentFail> {
    serde_json::from_value::<Scope>(req.get("scope").cloned().unwrap_or(Value::Null))
        .map_err(|e| refuse("scope", &format!("an agent query names its scope: {e}")))
}

/// Serve one agent query. `principal` comes from the gate, never from the line.
pub fn serve(
    source: &dyn AgentSource,
    principal: &str,
    query: &str,
    req: &Value,
) -> Result<Value, AgentFail> {
    if !is_agent_query(query) {
        return Err(refuse(
            "query",
            &format!("{query:?} is not a query this server serves"),
        ));
    }
    if query == "agent_endpoint" {
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("name", "an endpoint query names the endpoint"))?;
        // The declaration is the operator's, not a job's, so the frame names no scope.
        let (class, hosts) = source
            .endpoint(name)
            .ok_or_else(|| AgentFail::NotFound(format!("no endpoint {name:?} is declared")))?;
        return Ok(json!({"name": name, "class": class, "hosts": hosts}));
    }
    let scope = scope_of(req)?;
    let (inc, lifecycle) = source
        .incarnation(principal, &scope)
        .ok_or_else(|| AgentFail::NotFound("no such scope".into()))?;
    if query == "agent_output" {
        let out = source
            .output(&inc)
            .map_err(|e| AgentFail::Failed(format!("the output was not readable: {e}")))?
            .ok_or_else(|| AgentFail::NotFound("no output is captured for the scope".into()))?;
        if out.gaps {
            return Err(refuse(
                "output-has-gaps",
                "the capture recorded a loss of bytes, so the output is not a reply",
            ));
        }
        if !out.complete {
            return Err(refuse(
                "output-incomplete",
                "the output stream has not ended, so the output is not a reply",
            ));
        }
        if out.bytes.len() > MAX_OUTPUT_BYTES {
            return Err(refuse(
                "output-too-large",
                &format!(
                    "{} bytes exceeds the {MAX_OUTPUT_BYTES} an agent_output frame carries; nothing was truncated",
                    out.bytes.len()
                ),
            ));
        }
        let digest = {
            use sha2::{Digest, Sha256};
            format!("sha256:{}", hex::encode(Sha256::digest(&out.bytes)))
        };
        return Ok(json!({
            "scope": scope, "incarnation": inc.to_string(),
            "bytes": out.bytes.len(), "sha256": digest,
            "output_hex": hex::encode(&out.bytes),
        }));
    }
    let pids = source
        .descendants(&inc, lifecycle)
        .map_err(|e| AgentFail::Failed(format!("the inventory was not readable: {e}")))?;
    Ok(json!({
        "scope": scope, "incarnation": inc.to_string(),
        "lifecycle": format!("{lifecycle:?}").to_lowercase(),
        "descendants": pids, "complete": true,
    }))
}

/// Every pid listed in `dir/cgroup.procs` and, when `recursive`, in every directory below it. Any unreadable
/// file, a tree deeper than [`MAX_TREE_DEPTH`] and a list over [`MAX_PIDS`] are errors: a short list would read
/// as "gone".
pub fn tree_pids(dir: &Path, recursive: bool) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    walk(dir, recursive, 0, &mut out)?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn walk(dir: &Path, recursive: bool, depth: usize, out: &mut Vec<u32>) -> Result<(), String> {
    if depth > MAX_TREE_DEPTH {
        return Err(format!("the cgroup tree is deeper than {MAX_TREE_DEPTH}"));
    }
    let procs = std::fs::read_to_string(dir.join("cgroup.procs"))
        .map_err(|e| format!("{}: {e}", dir.join("cgroup.procs").display()))?;
    for p in procs.split_whitespace() {
        let pid = p
            .parse::<u32>()
            .map_err(|_| format!("{}: {p:?} is not a pid", dir.display()))?;
        out.push(pid);
        if out.len() > MAX_PIDS {
            return Err(format!("more than {MAX_PIDS} pids"));
        }
    }
    if !recursive {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let ty = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        if ty.is_dir() {
            walk(&entry.path(), recursive, depth + 1, out)?;
        }
    }
    Ok(())
}

/// The inventory of the cgroup directory `dir` of an incarnation in `lifecycle`. A directory that is gone is
/// an empty list only for a `removed` incarnation.
pub fn inventory_of_dir(
    dir: &Path,
    lifecycle: Lifecycle,
    defeat: AgentDefeat,
) -> Result<Vec<u32>, String> {
    let recursive = defeat != AgentDefeat::LeafOnlyInventory;
    // SCOUT(fastenv-every-release-confirms-cleanup) EDIT: natural exit and stop will go through
    // confirm_cleanup, which removes the cgroup dir (recovery.rs kill_and_remove -> remove_cgroup). An
    // absent dir is an error here for any lifecycle but Removed, so agent_inventory on an Exited
    // incarnation would fail. Either keep the dir for exited incarnations or let an absent dir read
    // empty for a confirmed-clean Exited one.
    if !dir.exists() {
        if lifecycle == Lifecycle::Removed || defeat == AgentDefeat::AbsentIsEmpty {
            return Ok(vec![]);
        }
        return Err(format!(
            "{} is absent and the incarnation is {lifecycle:?}, not removed",
            dir.display()
        ));
    }
    tree_pids(dir, recursive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{DeploymentId, ServiceId};
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;

    const INC: &str = "00000000-0000-4000-8000-000000000001";

    fn scope(service: &str) -> Scope {
        Scope {
            deployment_id: DeploymentId::parse("monorepo").unwrap(),
            service_id: ServiceId::parse(service).unwrap(),
        }
    }

    fn req(query: &str, service: &str) -> Value {
        json!({"protocol": 1, "query": query, "scope": scope(service), "name": "vendor"})
    }

    struct Script {
        output: RefCell<Option<CapturedOutput>>,
        pids: RefCell<Result<Vec<u32>, String>>,
        owner: &'static str,
    }

    impl Script {
        fn new() -> Script {
            Script {
                output: RefCell::new(Some(CapturedOutput {
                    bytes: br#"{"result":"done"}"#.to_vec(),
                    complete: true,
                    gaps: false,
                })),
                pids: RefCell::new(Ok(vec![])),
                owner: "agent-user",
            }
        }
    }

    impl AgentSource for Script {
        fn endpoint(&self, name: &str) -> Option<(String, Vec<String>)> {
            (name == "vendor").then(|| ("vendor_connect".into(), vec!["api.anthropic.com".into()]))
        }
        fn incarnation(
            &self,
            principal: &str,
            scope: &Scope,
        ) -> Option<(IncarnationId, Lifecycle)> {
            (principal == self.owner && scope.service_id.to_string() == "job")
                .then(|| (IncarnationId::parse(INC).unwrap(), Lifecycle::Exited))
        }
        fn output(&self, _: &IncarnationId) -> Result<Option<CapturedOutput>, String> {
            Ok(self.output.borrow_mut().take())
        }
        fn descendants(&self, _: &IncarnationId, _: Lifecycle) -> Result<Vec<u32>, String> {
            self.pids.borrow().clone()
        }
    }

    fn code(r: Result<Value, AgentFail>) -> String {
        match r {
            Ok(v) => panic!("expected a failure, got {v}"),
            Err(AgentFail::Refused(r)) => r.field.to_string(),
            Err(AgentFail::NotFound(m)) => format!("not_found:{m}"),
            Err(AgentFail::Failed(m)) => format!("failed:{m}"),
        }
    }

    #[test]
    fn the_three_frames_answer_what_the_source_holds() {
        let s = Script::new();
        *s.pids.borrow_mut() = Ok(vec![41, 42]);
        let e = serve(
            &s,
            "agent-user",
            "agent_endpoint",
            &req("agent_endpoint", "job"),
        )
        .unwrap();
        assert_eq!(e["class"], "vendor_connect");
        assert_eq!(e["hosts"], json!(["api.anthropic.com"]));
        let o = serve(
            &s,
            "agent-user",
            "agent_output",
            &req("agent_output", "job"),
        )
        .unwrap();
        assert_eq!(o["bytes"], 17);
        assert_eq!(o["output_hex"], hex::encode(br#"{"result":"done"}"#));
        assert!(o["sha256"].as_str().unwrap().starts_with("sha256:"));
        let i = serve(
            &s,
            "agent-user",
            "agent_inventory",
            &req("agent_inventory", "job"),
        )
        .unwrap();
        assert_eq!(i["descendants"], json!([41, 42]));
        assert_eq!(i["complete"], true);
    }

    #[test]
    fn another_principal_and_an_unknown_scope_are_both_no_such_scope() {
        let s = Script::new();
        for q in ["agent_output", "agent_inventory"] {
            assert_eq!(
                code(serve(&s, "stranger", q, &req(q, "job"))),
                "not_found:no such scope"
            );
            assert_eq!(
                code(serve(&s, "agent-user", q, &req(q, "other"))),
                "not_found:no such scope"
            );
        }
    }

    #[test]
    fn malformed_frames_are_refused_by_name() {
        let s = Script::new();
        assert_eq!(
            code(serve(
                &s,
                "agent-user",
                "agent_output",
                &json!({"query": "agent_output"})
            )),
            "scope"
        );
        assert_eq!(
            code(serve(
                &s,
                "agent-user",
                "agent_endpoint",
                &json!({"query": "agent_endpoint", "scope": scope("job")})
            )),
            "name"
        );
        assert_eq!(
            code(serve(&s, "agent-user", "agent_nope", &json!({}))),
            "query"
        );
        assert!(code(serve(
            &s,
            "agent-user",
            "agent_endpoint",
            &json!({"query": "agent_endpoint", "scope": scope("job"), "name": "other"})
        ))
        .starts_with("not_found"));
    }

    #[test]
    fn oversize_incomplete_and_gapped_output_is_refused_by_name_never_truncated() {
        let s = Script::new();
        let big = |complete, gaps, n| CapturedOutput {
            bytes: vec![b'x'; n],
            complete,
            gaps,
        };
        let r = req("agent_output", "job");
        *s.output.borrow_mut() = Some(big(true, false, MAX_OUTPUT_BYTES + 1));
        assert_eq!(
            code(serve(&s, "agent-user", "agent_output", &r)),
            "output-too-large"
        );
        *s.output.borrow_mut() = Some(big(false, false, 3));
        assert_eq!(
            code(serve(&s, "agent-user", "agent_output", &r)),
            "output-incomplete"
        );
        *s.output.borrow_mut() = Some(big(true, true, 3));
        assert_eq!(
            code(serve(&s, "agent-user", "agent_output", &r)),
            "output-has-gaps"
        );
        *s.output.borrow_mut() = Some(big(true, false, MAX_OUTPUT_BYTES));
        let ok = serve(&s, "agent-user", "agent_output", &r).unwrap();
        assert_eq!(ok["bytes"], MAX_OUTPUT_BYTES);
        assert!(
            ok.to_string().len() < (1 << 20),
            "the reply fits the frame bound"
        );
    }

    #[test]
    fn an_unreadable_inventory_is_an_error_never_an_empty_list() {
        let s = Script::new();
        *s.pids.borrow_mut() = Err("cgroup.procs: permission denied".into());
        assert!(code(serve(
            &s,
            "agent-user",
            "agent_inventory",
            &req("agent_inventory", "job")
        ))
        .starts_with("failed:"));
    }

    fn tree(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agent-wire-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::write(d.join("cgroup.procs"), "10\n11\n").unwrap();
        fs::write(d.join("a/cgroup.procs"), "").unwrap();
        fs::write(d.join("a/b/cgroup.procs"), "12\n").unwrap();
        d
    }

    #[test]
    fn the_inventory_reads_every_cgroup_below_the_job() {
        let d = tree("rec");
        assert_eq!(
            inventory_of_dir(&d, Lifecycle::Running, AgentDefeat::None).unwrap(),
            vec![10, 11, 12]
        );
        fs::write(d.join("a/b/cgroup.procs"), "zz\n").unwrap();
        assert!(inventory_of_dir(&d, Lifecycle::Running, AgentDefeat::None).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    /// Defeat run: a leaf-only inventory misses the nested survivor the recursive one finds.
    #[test]
    fn defeat_run_a_leaf_only_inventory_misses_a_nested_survivor() {
        let d = tree("leaf");
        let leaf =
            inventory_of_dir(&d, Lifecycle::Running, AgentDefeat::LeafOnlyInventory).unwrap();
        assert_eq!(leaf, vec![10, 11], "the defeat must lose pid 12");
        let full = inventory_of_dir(&d, Lifecycle::Running, AgentDefeat::None).unwrap();
        assert!(full.contains(&12));
        let _ = fs::remove_dir_all(&d);
    }

    // SCOUT(fastenv-every-release-confirms-cleanup) TEST: change the Exited case in the
    // `for lc in [Running, Exited, Uncertain]` loop if inventory_of_dir accepts an absent dir for a
    // confirmed-clean Exited incarnation (the EDIT marker in inventory_of_dir above).
    #[test]
    fn an_absent_cgroup_is_empty_only_for_a_removed_incarnation() {
        let gone = std::env::temp_dir().join(format!("agent-wire-gone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&gone);
        assert_eq!(
            inventory_of_dir(&gone, Lifecycle::Removed, AgentDefeat::None).unwrap(),
            Vec::<u32>::new()
        );
        for lc in [Lifecycle::Running, Lifecycle::Exited, Lifecycle::Uncertain] {
            assert!(
                inventory_of_dir(&gone, lc, AgentDefeat::None).is_err(),
                "{lc:?}"
            );
        }
        // Defeat: the switch makes an absent cgroup empty whatever the journal says.
        assert!(inventory_of_dir(&gone, Lifecycle::Running, AgentDefeat::AbsentIsEmpty).is_ok());
    }
}
