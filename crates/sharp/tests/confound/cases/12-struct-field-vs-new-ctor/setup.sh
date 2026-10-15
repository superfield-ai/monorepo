#!/usr/bin/env bash
# D3: a adds a field to Config and initialises it in Config::new. b rewrites
# a constructor in another file as a struct literal of the old shape. Each
# file merges clean; the literal misses the new field. No default is known,
# so the honest outcome is a dilemma, never a clean broken tree.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_struct_field

cat > src/lib.rs <<'EOF'
pub mod config;
pub mod env;
EOF
cat > src/config.rs <<'EOF'
pub struct Config {
    pub host: String,
}

impl Config {
    pub fn new(host: &str) -> Self {
        Config {
            host: host.to_string(),
        }
    }
}
EOF
cat > src/env.rs <<'EOF'
use crate::config::Config;

pub fn from_env() -> Config {
    Config::new("localhost")
}
EOF
commit base

branch a
cat > src/config.rs <<'EOF'
pub struct Config {
    pub host: String,
    pub port: u16,
}

impl Config {
    pub fn new(host: &str) -> Self {
        Config {
            host: host.to_string(),
            port: 80,
        }
    }
}
EOF
commit "a: add port field"

branch b
cat > src/env.rs <<'EOF'
use crate::config::Config;

pub fn from_env() -> Config {
    Config {
        host: std::env::var("HOST").unwrap_or_else(|_| "localhost".to_string()),
    }
}
EOF
commit "b: build config from HOST"
