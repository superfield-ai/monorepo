sed -i -e '/cfg.flowd_endpoint.value/a\
    cfg.flowd_endpoint.layer = forge_core::config::Layer::Global;' tests/flowd_v2_migration.rs
