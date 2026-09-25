sed -i -e '/let db_path = repo.join("test.plan");/i\
    let mut cfg = _db.config().clone();\
    cfg.flowd_endpoint.value = "https://127.0.0.1:9999".to_string();\
    cfg.flowd_socket.value = std::path::PathBuf::from("/nonexistent");\
    _db.set_config(cfg);' tests/flowd_v2_migration.rs
