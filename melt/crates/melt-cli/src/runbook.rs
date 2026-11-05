//! `melt runbook validate|emit` and `melt new-upgrade`. Running steps needs a key and a person, which arrive in the next slice.

use melt_runbook::{check, exemplar, to_yaml};
use std::fs;
use std::io;
use std::path::Path;

/// The runbook name a file name gives: lowercase letters, digits, dashes.
pub fn valid_name(name: &str) -> bool {
    crate::new::valid_name(name)
}

/// Every problem in the file at `path`, one line each. Empty means the runbook is valid.
pub fn validate_file(path: &Path) -> Result<(), Vec<String>> {
    let text = fs::read_to_string(path)
        .map_err(|e| vec![format!("cannot read {}: {e}", path.display())])?;
    check(&text)
        .map(|_| ())
        .map_err(|v| v.iter().map(|x| x.to_string()).collect())
}

/// The exemplar runbook named `name`, of the kind its name declares, as YAML.
pub fn emit(name: &str) -> Result<String, String> {
    if !valid_name(name) {
        return Err(
            "name must be lowercase letters, digits, and dashes, starting with a letter".into(),
        );
    }
    let text = to_yaml(&exemplar(name))?;
    // The emitter must never hand out a runbook its own validator refuses.
    check(&text).map_err(|v| format!("internal error: exemplar is invalid: {}", v[0]))?;
    Ok(text)
}

/// Write `runbooks/<name>.yaml` under `root`. An existing file is never overwritten.
pub fn new_upgrade(root: &Path, name: &str) -> Result<(), String> {
    let text = emit(name)?;
    let path = root.join("runbooks").join(format!("{name}.yaml"));
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    write(&path, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn write(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("melt-rb-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_new_upgrade_validates_and_is_never_overwritten() {
        let d = scratch("new");
        new_upgrade(&d, "v2-db").unwrap();
        let p = d.join("runbooks/v2-db.yaml");
        assert_eq!(validate_file(&p), Ok(()));
        assert!(new_upgrade(&d, "v2-db")
            .unwrap_err()
            .contains("already exists"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_broken_runbook_lists_every_problem_and_a_missing_file_is_an_error() {
        let d = scratch("bad");
        new_upgrade(&d, "v2-db").unwrap();
        let p = d.join("runbooks/v2-db.yaml");
        let text = fs::read_to_string(&p).unwrap();
        // Positive control above: the untouched file is valid. Now drop the eager rollback step's id.
        fs::write(
            &p,
            text.replace("prod:rollback-eager", "prod:something-else"),
        )
        .unwrap();
        let problems = validate_file(&p).unwrap_err();
        assert!(!problems.is_empty(), "{problems:?}");
        assert!(validate_file(&d.join("missing.yaml")).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn emit_operation_prints_a_valid_operation_runbook() {
        let text = emit("operation").unwrap();
        let flow = check(&text).unwrap_or_else(|v| panic!("{v:?}"));
        assert_eq!(
            melt_runbook::RunbookKind::of_runbook(&flow.name),
            melt_runbook::RunbookKind::Operation
        );
        let ids: Vec<&str> = flow.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "dev:authorize-operation",
                "dev:operate",
                "dev:verify-operation"
            ]
        );
        assert!(text.contains("MELT_TARGET: host"), "{text}");
        let d = scratch("op");
        new_upgrade(&d, "operation-add-user").unwrap();
        assert_eq!(
            validate_file(&d.join("runbooks/operation-add-user.yaml")),
            Ok(())
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn names_that_could_escape_the_runbooks_directory_are_refused() {
        let d = scratch("names");
        for bad in ["", "../x", "A", "a/b", "1a"] {
            assert!(new_upgrade(&d, bad).is_err(), "{bad}");
        }
        assert!(!d.join("runbooks").exists());
        let _ = fs::remove_dir_all(&d);
    }
}
