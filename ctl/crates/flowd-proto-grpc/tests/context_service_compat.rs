//! Protocol compatibility for `ctx-flowd-service`: the context service is an
//! addition to `flowd.proto`. The `Flowd` and `FlowdAdmin` services keep every
//! RPC they had, and the `ContextService` carries the documented surface.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

fn services() -> std::collections::BTreeMap<String, Vec<String>> {
    let text = std::fs::read_to_string(
        std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("proto/flowd.proto"),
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

/// The five RPCs that only ever answered `unimplemented` (PreviewRun, GetOperation,
/// LookupRequest, CancelOperation, RenewOperationLease) are gone, and nothing else moved.
#[test]
fn the_flowd_service_has_the_ten_implemented_rpcs_and_not_the_five_deleted_ones() {
    let s = services();
    assert_eq!(
        s["Flowd"],
        [
            "GetServerInfo",
            "BeginExecution",
            "SubmitRun",
            "GetExecution",
            "PerformGate",
            "WatchOperation",
            "CancelExecution",
            "CreateChildSession",
            "RotateCredential",
            "RevokeSession"
        ]
    );
    assert_eq!(s["FlowdAdmin"], ["EnrollController", "RevokeSession"]);
    for deleted in [
        "PreviewRun",
        "GetOperation",
        "LookupRequest",
        "CancelOperation",
        "RenewOperationLease",
    ] {
        assert!(!s["Flowd"].iter().any(|rpc| rpc == deleted), "{deleted}");
    }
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
