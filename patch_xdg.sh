sed -i -e '/\.current_dir(&repo)/a\
        .env("XDG_CONFIG_HOME", repo.join("xdg"))' tests/flowd_v2_migration.rs
