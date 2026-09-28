sed -i -e '/let (repo, _db) = repo_with_ready_feature("v2-merge", "a");/a\
    let db_path = repo.join("test.plan");\
    _db.save_to(&db_path).unwrap();' tests/flowd_v2_migration.rs
sed -i -e '/\.args(\["merge-feature", "a"\])/i\
        .args(["--db", db_path.to_str().unwrap()])' tests/flowd_v2_migration.rs
