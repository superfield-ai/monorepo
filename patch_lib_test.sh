sed -i -e '/mod tests {/a\
    #[tokio::test]\
    async fn gate_rpc_without_backend_fails() {\
        let store = SessionStore::new("test");\
        let svc = FlowdService::new_with_session_store("test", store.clone());\
        let token = store.test_create_admin_token();\
        let mut req = tonic::Request::new(pb::PerformGateRequest {\
            action: Some(pb::GateAction {\
                r#type: pb::GateActionType::MergeFeature as i32,\
                feature_id: "f1".to_string(),\
                ..Default::default()\
            }),\
            idempotency_key: "idempotency_key".to_string(),\
        });\
        req.metadata_mut().insert("authorization", tonic::metadata::MetadataValue::try_from(format!("Bearer {}", token.as_str())).unwrap());\
        let resp = svc.perform_gate(req).await;\
        assert!(resp.is_err());\
        assert_eq!(resp.unwrap_err().code(), tonic::Code::Unimplemented);\
    }' crates/flowd-proto-grpc/src/lib.rs
