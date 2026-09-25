sed -i -e '/let svc = FlowdService::new_with_session_store/i\
    struct DummyGate;\
    impl forge_flowd_protocol::GateBackend for DummyGate {\
        fn perform_gate(&self, _action: &forge_flowd_protocol::GateAction) -> Result<serde_json::Value, forge_flowd_protocol::ProtocolError> {\
            Ok(serde_json::json!({}))\
        }\
    }' crates/flowd-client/tests/client_migration_tests.rs
sed -i -e 's/\.with_execution_backend(engine);/.with_execution_backend(engine).with_gate_backend(std::sync::Arc::new(DummyGate));/g' crates/flowd-client/tests/client_migration_tests.rs
