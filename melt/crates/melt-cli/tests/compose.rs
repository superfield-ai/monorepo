//! `melt deploy import-compose` and `export-compose` through the real binary. Pure file work: no container, no
//! engine and no network, so this never skips. The fixture is shared with `melt-runtime/tests/compose_ramp.rs`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../melt-runtime/tests/fixtures/compose")
        .join(name)
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("melt-compose-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn melt(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .arg("deploy")
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn a_supported_compose_file_imports_to_a_spec_that_passes_admission_and_exports_back() {
    let d = scratch("roundtrip");
    let spec = d.join("spec.yaml");
    let (code, out, err) = melt(&[
        "import-compose",
        fixture("supported.yaml").to_str().unwrap(),
        "--out",
        spec.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("result: mapped, no refusals"), "{out}");
    assert!(out.contains("passes Spec::parse"), "{out}");
    let text = fs::read_to_string(&spec).unwrap();
    assert!(text.contains("release: ramp-1"), "{text}");
    let compose = d.join("compose.yaml");
    let (code, out, err) = melt(&[
        "export-compose",
        spec.to_str().unwrap(),
        "--out",
        compose.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        out.contains("the file imports again to the same workloads"),
        "{out}"
    );
    let back = d.join("spec2.yaml");
    let (code, out, _) = melt(&[
        "import-compose",
        compose.to_str().unwrap(),
        "--out",
        back.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        fs::read_to_string(&spec).unwrap(),
        fs::read_to_string(&back).unwrap(),
        "spec -> compose -> spec must be the same spec"
    );
}

#[test]
fn the_mapping_report_is_deterministic() {
    let f = fixture("supported.yaml");
    let args = ["import-compose", f.to_str().unwrap()];
    let (_, a, _) = melt(&args);
    let (_, b, _) = melt(&args);
    assert_eq!(a, b);
    assert!(a.contains("report only: no --out"), "{a}");
}

#[test]
fn a_refused_conversion_exits_2_and_publishes_nothing() {
    let d = scratch("refused");
    let bad = d.join("bad.yaml");
    let text = fs::read_to_string(fixture("supported.yaml"))
        .unwrap()
        .replace(
            "    network_mode: none\n",
            "    network_mode: none\n    privileged: true\n",
        );
    fs::write(&bad, text).unwrap();
    let spec = d.join("spec.yaml");
    let (code, out, _) = melt(&[
        "import-compose",
        bad.to_str().unwrap(),
        "--out",
        spec.to_str().unwrap(),
    ]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("refused services.web.privileged"), "{out}");
    assert!(out.contains("Nothing runnable was published"), "{out}");
    assert!(!spec.exists(), "a refused import must not leave a spec");
}

#[test]
fn an_export_the_spec_cannot_support_is_refused_and_no_file_exists() {
    let d = scratch("export-refused");
    let spec = d.join("spec.yaml");
    let img =
        "r.example/a:1@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    fs::write(
        &spec,
        format!("release: r1\nruntime: {{ root: /home/m, cgroup: /sys/fs/cgroup/melt }}\njobs:\n  - name: seed\n    image: {img}\nservices:\n  - name: web\n    image: {img}\n    health: {{ kind: tcp, port: 80 }}\n"),
    )
    .unwrap();
    let out_file = d.join("compose.yaml");
    let (code, out, _) = melt(&[
        "export-compose",
        spec.to_str().unwrap(),
        "--out",
        out_file.to_str().unwrap(),
    ]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("refused jobs.seed"), "{out}");
    assert!(!out_file.exists());
}
