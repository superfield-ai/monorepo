sed -i -e '/let token = store.test_create_admin_token();/c\
        let token = "test-token";\
        store.register_simple_session(token, "s-1", vec!["gate.perform".to_string()], 9999999999);' crates/flowd-proto-grpc/src/lib.rs
