sed -i -e '/_db.save(&db_path).unwrap();/a\
    let (_, f) = _db.feature("a").unwrap();\
    let real_sha = f.branch_sha.clone().unwrap();\
    seed_passing_run(&db_path, &real_sha, "b87bdd5ab675c914");' tests/flowd_v2_migration.rs
