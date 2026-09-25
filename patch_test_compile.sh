sed -i -e 's/_db.feature("a")/_db.features.get("a")/g' tests/flowd_v2_migration.rs
sed -i -e 's/seed_passing_run(&db_path, &real_sha, "b87bdd5ab675c914");/seed_passing_run(\&repo, "v2-merge", \&real_sha, "b87bdd5ab675c914");/g' tests/flowd_v2_migration.rs
