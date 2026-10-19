# Shared helpers for confound case setup scripts. Sourced, not executed.
# Every function uses only git and coreutils. `crate` writes the same files
# `cargo init --lib --vcs none --name <name>` would, so a case needs no cargo
# at setup time; cargo is only needed by the case's `check`.
# shellcheck shell=bash
set -euo pipefail

# repo_init <dir>: create an empty repository on branch main and cd into it.
repo_init() {
  mkdir -p "$1"
  cd "$1"
  git init -q -b main .
  git config user.email corpus@sharp.test
  git config user.name corpus
  git config core.autocrlf false
  git config merge.renames true
}

# crate <name>: a tiny library crate with no dependencies (cargo init --lib).
crate() {
  mkdir -p src
  cat > Cargo.toml <<EOF
[package]
name = "$1"
version = "0.1.0"
edition = "2021"

[dependencies]
EOF
}

# commit <message>: stage everything and commit.
commit() {
  git add -A
  git commit -q -m "$1"
}

# branch <name>: start <name> from main.
branch() {
  git checkout -q -b "$1" main
}
