// org_vm_default_build.rs (tests/) — the default build carries no snapshot code
// (fastenv-vm-snapshot-resume-dedup).
//
// The `vm-snapshot` module is behind a cargo feature. This test reads the bytes of its own test
// executable, which links the fastenv library, and looks for the module's symbol path. Without the
// feature it must be absent. With the feature it must be present, which is the control: it proves
// the search can find the symbols when they exist.

use std::fs;

#[test]
fn the_snapshot_module_is_absent_from_the_default_build() {
    // Link fastenv in every build, so the search below is over a binary that holds fastenv code.
    let _ = std::hint::black_box(fastenv::org_vm::OrgId::new("default-build"));
    // Control, feature build only: call into the module so the linker keeps its symbols.
    #[cfg(feature = "vm-snapshot")]
    {
        let dir = tempfile::tempdir().unwrap();
        let store = fastenv::vm_snapshot::store::ChunkStore::open(&dir.path().join("c"), "o", "k");
        std::hint::black_box(&store);
        assert!(store.is_ok());
    }
    // Built at run time, so this file's own string table does not hold the needle.
    let needle: String = ["vm", "snapshot"].join("_");
    let exe = fs::read(std::env::current_exe().unwrap()).unwrap();
    let found = exe.windows(needle.len()).any(|w| w == needle.as_bytes());
    // Control in every build: the same search finds a symbol of the default `org_vm` module, which
    // proves fastenv is linked in and the search can see its symbols.
    let default_needle: String = ["5OrgId", "3new"].concat();
    assert!(
        exe.windows(default_needle.len())
            .any(|w| w == default_needle.as_bytes()),
        "control: the default org_vm symbols are in the binary"
    );
    if cfg!(feature = "vm-snapshot") {
        assert!(
            found,
            "control: with the feature on, the module's symbols are in the binary"
        );
    } else {
        assert!(
            !found,
            "a snapshot symbol is compiled into the default build"
        );
    }
}
