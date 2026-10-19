#!/usr/bin/env bash
# Defeat runs for `ci-docker-test-lane` order (e): the leaf-per-bind guards,
# the egress limit, and the three signal rewrites. Each defeat edits one
# source file, runs the named tests, requires each to FAIL, and restores the
# file by copy. Docker-gated tests need this host's docker and alpine:3.
set -u
cd "$(git rev-parse --show-toplevel)"
export CARGO_BUILD_JOBS=2
B=crates/flowd/src/docker_api/binds.rs
defeat() {
  # defeat <name> <file> <cargo-test-args> <tests> <from> <to> [<from> <to> ...]
  local name=$1 file=$2 cargo_args=$3 tests=$4; shift 4
  cp "$file" "$file.defeat-bak"
  python3 - "$file" "$@" <<'EOF'
import sys
p, *pairs = sys.argv[1:]
s = open(p).read()
for a, b in zip(pairs[::2], pairs[1::2]):
    assert a in s, a
    s = s.replace(a, b, 1)
open(p, "w").write(s)
EOF
  echo "defeat: $name"
  for t in $tests; do
    # shellcheck disable=SC2086
    if nice cargo test $cargo_args "$t" -- --test-threads=1 2>&1 | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$file.defeat-bak" "$file" && rm "$file.defeat-bak"
}
FL="-p forge-flowd --lib"
defeat "rename without NOREPLACE" $B "$FL" a_blocked_return_overwrites_nothing \
  '            libc::RENAME_NOREPLACE,' '            0,'
defeat "no dev/inode check after the move" $B "$FL" a_swap_between_check_and_move \
  'a.st_dev == st.st_dev && a.st_ino == st.st_ino &&' 'true &&'
defeat "no ancestry check" $B "$FL" the_ancestry_check_refuses \
  'if !md.is_dir() || mode & 0o022 != 0 || bad_owner {' 'if false && bad_owner {'
defeat "EXDEV not refused" $B "$FL" a_source_on_another_filesystem \
  'if st.st_dev != self.binds_dev {' 'if false {' \
  'Err(e) if e.raw_os_error() == Some(libc::EXDEV) =>' 'Err(e) if false && e.raw_os_error().is_some() =>'
defeat "ledger written after the hook" $B "$FL" the_ledger_is_written_before_the_move \
  '        self.record(json!({
            "event": "move-in",' '        if let Some(hook) = self.before_move.as_mut() {
            hook(source);
        }
        self.record(json!({
            "event": "move-in",' \
  '        if let Some(hook) = self.before_move.as_mut() {
            hook(source);
        }
        match rename_noreplace' '        match rename_noreplace'
defeat "reconcile deletes what it cannot restore" $B "$FL" reconcile_restores_after_a_crash \
  'Err(e) => out.push(kept(format!("cannot move it back: {e}"))),' \
  'Err(e) => { let _ = std::fs::remove_dir_all(&leaf); out.push(kept(format!("cannot move it back: {e}"))) }'
defeat "nested sources allowed" $B "$FL" nested_sources_are_refused \
  '.find(|a| source.starts_with(a) || a.starts_with(source))' '.find(|_| false)'
defeat "symlinks followed beneath the TMPDIR" $B "$FL" a_symlink_in_the_source_path_is_refused \
  '        RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
    )' '        RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS,
    )'
defeat "no ACLs on the leaf" $B "$FL" \
  "a_bind_moves_into_a_leaf_and_returns a_65534_child_gets_the_leaf_whatever" \
  'fn grant_tree(dir: &OwnedFd, job_uid: u32) -> Result<(), String> {
' 'fn grant_tree(dir: &OwnedFd, job_uid: u32) -> Result<(), String> {
    if job_uid != u32::MAX - 1 {
        return Ok(());
    }
'
P=crates/flowd/src/docker_api/create_policy.rs
defeat "granted network for an unlisted project" $P "$FL" refuses_egress_not_allowed \
  '!internal && !scope.egress_projects.contains(&scope.project),' 'false,'
M=crates/flowd/src/docker_api/mod.rs
defeat "granted-network warning on every run" $M "$FL" the_granted_network_warning_appears_only \
  '        self.granted_networks
            .iter()' '        ["always".to_string()]
            .iter()
            .chain(self.granted_networks.iter())'
defeat "slot released between workflow steps" crates/ci/src/workflow.rs "-p forge-ci --lib" \
  a_second_workflow_is_refused_while_the_first_still_holds \
  '    let slot_index = slot.index();' '    let slot_index = slot.index();
    drop(slot);
    let slot = ();'
defeat "signal guard does nothing" crates/ci/src/workflow_tests.rs "-p forge-ci --lib" \
  the_signal_guard_signals_when_the_test_panics \
  '        signal_parked(&self.0);' '        let _ = &self.0;'
defeat "secrets dir left 0700" crates/flowd/src/server.rs "$FL" \
  a_granted_secret_is_delivered_by_file_never_by_env \
  'PermissionsExt::from_mode(0o711),' 'PermissionsExt::from_mode(0o700),'
defeat "orphan custody ignored by slot acquire" crates/ci/src/slots.rs "-p forgectl --test binary" \
  ci_exec_command::a_step_whose_client_died \
  'Ok(()) if custody.contains(&index) => {' 'Ok(()) if false && custody.contains(&index) => {'
defeat "release path stops the ancestry walk early" $B "$FL" the_release_path_always_checks_up_to_the_root \
  'Self::open_inner(run_dir, tmpdir_root, job_uid, Path::new("/"))' \
  'Self::open_inner(run_dir, tmpdir_root, job_uid, run_dir.parent().unwrap())'
defeat "parent re-opened by path instead of the held fd" $B "$FL" \
  a_parent_swapped_for_a_symlink_after_the_check_does_not_redirect \
  '            reopen_parent_by_path: false,' '            reopen_parent_by_path: true,'
defeat "binds_root ancestry not checked at startup" $B "$FL" the_binds_root_is_made_at_startup \
  '    walk_ancestry(root, stop, me).map_err(|e| {' \
  '    let _ = (stop, me);
    Ok::<(), String>(()).map_err(|e: String| {'
