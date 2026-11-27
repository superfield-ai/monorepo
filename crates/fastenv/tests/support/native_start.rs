// What a native grant-host test does when its throwaway server does not start.
//
// With FASTENV_HOST_GRANT=1 the grant was asked for, so the test fails. Else it did not run: it says so
// by name, with the missing prerequisite, on the process's own stderr, which libtest does not capture, so
// the line is in the run log beside the test's `ok`. The tests that use this for the limits and
// inventory defeats are listed in ci/not-run-in-ci.tsv.

use std::io::Write;

#[allow(dead_code)]
pub fn started<T, E: std::fmt::Display>(start: Result<T, E>) -> Option<T> {
    let why = match start {
        Ok(h) => return Some(h),
        Err(why) => why,
    };
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("an unnamed test thread");
    let said = format!(
        "not run: {test}: needs the installed fastenv-ns with its AppArmor userns grant \
         (set FASTENV_HOST_GRANT=1 on a grant host) and a delegated cgroup: {why}"
    );
    assert!(
        std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1"),
        "{said}"
    );
    let _ = writeln!(std::io::stderr(), "{said}");
    None
}
