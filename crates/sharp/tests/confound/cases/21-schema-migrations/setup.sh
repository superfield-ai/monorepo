#!/usr/bin/env bash
# C8: both sides add a migration with the next sequence number. Different
# file names, so git merges clean; the migration order is now ambiguous.
# Cross-language: SQL, no compiler. The resource seam of
# git-backed-design §11 is what should catch it. Two valid orders: dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"

mkdir -p migrations .sharp
cat > migrations/0001_init.sql <<'EOF'
create table users (id integer primary key, name text not null);
EOF
cat > .sharp/resources.toml <<'EOF'
# Paths that form one resource. Two changesets that touch one resource
# interfere regardless of language (git-backed-design.md §11).
[[resource]]
name = "schema"
paths = ["migrations/*.sql"]
EOF
commit base

branch a
cat > migrations/0002_add_email.sql <<'EOF'
alter table users add column email text;
EOF
commit "a: add email column"

branch b
cat > migrations/0002_add_phone.sql <<'EOF'
alter table users add column phone text;
EOF
commit "b: add phone column"
