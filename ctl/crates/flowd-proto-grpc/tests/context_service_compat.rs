//! Protocol compatibility for `ctx-flowd-service`: the context service is an
//! addition to `flowd.proto`. The `Flowd` and `FlowdAdmin` services keep every
//! RPC they had, and the `ContextService` carries the documented surface.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

fn services() -> std::collections::BTreeMap<String, Vec<String>> {
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("proto/flowd.proto"),
    )
    .unwrap();
    let mut out = std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line
            .strip_prefix("service ")
            .and_then(|r| r.strip_suffix(" {"))
        {
            current = Some(name.to_string());
            out.insert(name.to_string(), Vec::new());
        } else if line == "}" {
            current = None;
        } else if let (Some(svc), Some(rpc)) = (&current, line.strip_prefix("rpc ")) {
            out.get_mut(svc)
                .unwrap()
                .push(rpc.split('(').next().unwrap().to_string());
        }
    }
    out
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: drop PreviewRun, GetOperation, LookupRequest, CancelOperation
// and RenewOperationLease from the expected Flowd list, and rename the test (it no longer keeps every RPC).
#[test]
fn the_existing_services_keep_every_rpc_they_had() {
    let s = services();
    assert_eq!(
        s["Flowd"],
        [
            "GetServerInfo",
            "PreviewRun",
            "BeginExecution",
            "SubmitRun",
            "GetExecution",
            "PerformGate",
            "GetOperation",
            "LookupRequest",
            "WatchOperation",
            "CancelOperation",
            "CancelExecution",
            "RenewOperationLease",
            "CreateChildSession",
            "RotateCredential",
            "RevokeSession"
        ]
    );
    assert_eq!(s["FlowdAdmin"], ["EnrollController", "RevokeSession"]);
}

#[test]
fn the_context_service_has_exactly_the_documented_surface() {
    assert_eq!(
        services()["ContextService"],
        [
            "Handshake",
            "PublishSource",
            "Capture",
            "ReadEvidence",
            "StageArtifact",
            "ReadArtifact",
            "Status"
        ]
    );
}
