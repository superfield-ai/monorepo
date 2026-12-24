use super::*;
use std::time::Duration;

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("build-logs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

/// Write `len` bytes at `path`, last modified `age` seconds after the epoch.
fn file(path: &Path, len: usize, age: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![b'x'; len]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(age))
        .unwrap();
}

#[test]
fn logs_and_reports_move_and_artefacts_stay() {
    let s = scratch("select");
    let build = s.join("wt");
    let logs = s.join("state/adopted");
    let wanted = [
        "logs/fast.log",
        "logs/deep/er/test.out",
        "run.log",
        "target/forge-test-skips.tsv",
        "target/report.json",
        "target/ccsd-evidence/m5/suite.log",
        "target/nextest/ci/junit.xml",
    ];
    let unwanted = [
        "run.sh",
        "target/debug/artifact",
        "target/debug/build.log",
        "target/.rustc_info.json",
        "t/store/journal.log",
        "melt/images/index.json",
    ];
    for p in wanted.iter().chain(&unwanted) {
        file(&build.join(p), 3, 10);
    }
    let kept = keep(&build, &logs, "feat", 1000).unwrap();
    assert_eq!(kept.dir, logs.join("feat"));
    assert_eq!((kept.files, kept.bytes), (7, 21));
    for p in wanted {
        assert!(logs.join("feat/wt").join(p).is_file(), "{p} must be kept");
        assert!(!build.join(p).exists(), "{p} is moved, not copied");
    }
    for p in unwanted {
        assert!(build.join(p).exists(), "{p} stays in the build dir");
        assert!(!logs.join("feat/wt").join(p).exists(), "{p}");
    }
}

#[test]
fn symlinks_are_never_followed() {
    let s = scratch("links");
    let build = s.join("wt");
    let outside = s.join("outside");
    file(&outside.join("secret.log"), 3, 10);
    std::fs::create_dir_all(&build).unwrap();
    for link in ["logs", "target"] {
        std::os::unix::fs::symlink(&outside, build.join(link)).unwrap();
    }
    std::os::unix::fs::symlink(outside.join("secret.log"), build.join("a.log")).unwrap();
    let logs = s.join("adopted");
    let kept = keep(&build, &logs, "feat", 1000).unwrap();
    assert_eq!(kept.files, 0);
    assert!(outside.join("secret.log").is_file());
    assert!(!logs.exists(), "nothing to keep, nothing created");
}

#[test]
fn a_symlink_in_the_destination_is_an_error_and_nothing_lands_behind_it() {
    let s = scratch("dest-link");
    let build = s.join("wt");
    file(&build.join("logs/run.log"), 3, 1);
    let outside = s.join("outside");
    std::fs::create_dir_all(&outside).unwrap();

    let linked_root = s.join("linked-root");
    std::os::unix::fs::symlink(&outside, &linked_root).unwrap();
    assert!(keep(&build, &linked_root, "feat", 100).is_err());

    for (n, link) in ["feat", "feat/wt", "feat/wt/logs"].iter().enumerate() {
        let logs = s.join(format!("adopted{n}"));
        let at = logs.join(link);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &at).unwrap();
        assert!(keep(&build, &logs, "feat", 100).is_err(), "{link}");
    }
    assert!(build.join("logs/run.log").is_file());
    assert!(files_under(&outside).unwrap().is_empty(), "no file left the root");
}

#[test]
fn the_cap_holds_and_the_oldest_go_first_across_features() {
    let s = scratch("cap");
    let logs = s.join("adopted");
    file(&logs.join("old/wt/logs/oldest.log"), 40, 1);
    file(&logs.join("mid/wt/logs/middle.log"), 40, 2);
    let build = s.join("wt");
    file(&build.join("logs/newest.log"), 40, 3);
    let kept = keep(&build, &logs, "new", 100).unwrap();
    assert_eq!(kept.dropped, vec![logs.join("old/wt/logs/oldest.log")]);
    assert!(!logs.join("old").exists(), "the emptied directories go");
    assert!(logs.join("mid/wt/logs/middle.log").is_file());
    assert!(logs.join("new/wt/logs/newest.log").is_file());
    let total: u64 = files_under(&logs).unwrap().iter().map(|f| f.1.len()).sum();
    assert!(total <= 100, "{total}");

    assert_eq!(
        enforce_cap(&logs, 0).unwrap(),
        vec![
            logs.join("mid/wt/logs/middle.log"),
            logs.join("new/wt/logs/newest.log"),
        ]
    );
    assert!(logs.is_dir(), "the root itself stays");
}

#[test]
fn a_file_larger_than_the_cap_does_not_push_the_others_out() {
    let s = scratch("large");
    let logs = s.join("adopted");
    file(&logs.join("old/wt/old.log"), 10, 1);
    let build = s.join("wt");
    file(&build.join("huge.log"), 101, 5);
    file(&build.join("small.log"), 10, 5);
    let kept = keep(&build, &logs, "new", 100).unwrap();
    assert_eq!(kept.too_large, vec![build.join("huge.log")]);
    assert!(kept.dropped.is_empty(), "{:?}", kept.dropped);
    assert!(logs.join("new/wt/small.log").is_file());
}

#[test]
fn a_second_dir_of_the_same_name_overwrites_nothing() {
    let s = scratch("again");
    let logs = s.join("adopted");
    for (n, len) in [(1, 3), (2, 4)] {
        let build = s.join(format!("{n}/wt"));
        file(&build.join("run.log"), len, 1);
        keep(&build, &logs, "feat", 100).unwrap();
    }
    let first = std::fs::metadata(logs.join("feat/wt/run.log")).unwrap();
    let second = std::fs::metadata(logs.join("feat/wt/run.log.1")).unwrap();
    assert_eq!((first.len(), second.len()), (3, 4));
}

#[test]
fn unusable_destinations_are_errors_and_move_nothing() {
    let s = scratch("bad");
    let build = s.join("wt");
    file(&build.join("run.log"), 3, 1);
    for id in ["", ".", "..", "a/b"] {
        assert!(keep(&build, &s.join("adopted"), id, 100).is_err(), "{id:?}");
    }
    assert!(keep(&build, Path::new("relative"), "feat", 100).is_err());
    assert!(keep(&build, &build.join("state"), "feat", 100).is_err());
    std::fs::write(s.join("file"), "").unwrap();
    assert!(keep(&build, &s.join("file"), "feat", 100).is_err());
    assert!(build.join("run.log").is_file());
}

#[test]
fn the_copy_for_another_file_system_keeps_the_time_and_overwrites_nothing() {
    let s = scratch("copy");
    let from = s.join("from.log");
    file(&from, 5, 77);
    let to = s.join("to.log");
    copy_keeping_time(&from, &to).unwrap();
    let meta = std::fs::metadata(&to).unwrap();
    assert_eq!(meta.len(), 5);
    assert_eq!(
        meta.modified().unwrap(),
        SystemTime::UNIX_EPOCH + Duration::from_secs(77)
    );
    assert!(copy_keeping_time(&from, &to).is_err());
    assert!(to.is_file(), "a refused copy leaves the file that was there");
}

/// Every entry under `dir` (files, directories, links), for a "nothing was
/// created" check that an empty directory cannot slip past.
fn everything_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for (path, meta) in entries(&d).unwrap() {
            if meta.is_dir() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out
}

#[test]
fn a_symlink_in_the_log_directory_is_refused_by_name_and_nothing_is_created_through_it() {
    let s = scratch("named-link");
    let build = s.join("wt");
    file(&build.join("logs/deep/run.log"), 3, 1);
    file(&build.join("run.log"), 3, 1);
    for (n, link) in ["feat", "feat/wt", "feat/wt/logs"].iter().enumerate() {
        let outside = s.join(format!("outside{n}"));
        std::fs::create_dir_all(&outside).unwrap();
        let logs = s.join(format!("adopted{n}"));
        let at = logs.join(link);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &at).unwrap();
        let why = keep(&build, &logs, "feat", 100).unwrap_err();
        assert!(why.contains(&at.display().to_string()), "{link}: {why}");
        assert!(why.contains("symlink"), "{link}: {why}");
        assert!(
            everything_under(&outside).is_empty(),
            "{link}: something was created behind the link: {:?}",
            everything_under(&outside)
        );
    }
    assert!(build.join("logs/deep/run.log").is_file());
    assert!(build.join("run.log").is_file());
}

#[test]
fn a_symlinked_feature_directory_is_refused_even_with_no_logs_to_move() {
    let s = scratch("empty-link");
    let build = s.join("wt");
    std::fs::create_dir_all(&build).unwrap();
    let outside = s.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let logs = s.join("adopted");
    std::fs::create_dir_all(&logs).unwrap();
    std::os::unix::fs::symlink(&outside, logs.join("feat")).unwrap();
    let why = keep(&build, &logs, "feat", 100).unwrap_err();
    assert!(why.contains(&logs.join("feat").display().to_string()), "{why}");
    assert!(everything_under(&outside).is_empty());
}
