//! `melt` command line. Today: `melt --version`, `melt new`, `melt migrate`, `melt check` (the ledger and the architecture lints), `melt runbook validate|emit`, `melt new-upgrade`, `melt doctor`, `melt lint-tests`, `melt fixtures check|record`, `melt web-bundle sign|verify`, and `melt telemetry top|findings|search|trace|explain|changes|metrics` (the agent reading surface), `melt deploy` (a release as OCI images on `melt-runtime`), `melt registry serve` (the node registry on loopback), and `melt dev run|hold|up|stop` (a whole native deployment on a private fastenv server, removed afterwards).
//! `melt cred ROLE` is CCSD's program of that role, run in this process with the project's settings filled in (`cred`).
//! `melt dev scan|private-keys|check-clean` check what a dev run left (the library: `dev_leak`, `dev_clean`).

mod arch;
mod compose;
mod cred;
mod deploy;
mod dev_ccsd;
mod dev_plan;
mod dev_run;
mod doctor;
mod image;
mod init_host;
mod ledger;
mod migrate_cmd;
mod native_deploy;
mod new;
mod prune_cmd;
mod registry_serve;
mod replica_credentials;
mod runbook;
mod runbook_run;
mod scheduler_wiring;
mod telemetry_cmd;
mod web_bundle;
mod web_bundle_ccsd;

use ledger::{counts, parse, problems, Status};
use melt_cli::{dev_clean, dev_leak};
use std::path::Path;
use std::process::ExitCode;

const LEDGER: &str = "docs/blueprint/conformance.yaml";

fn check(root: &Path, strict: bool) -> Result<bool, String> {
    let path = root.join(LEDGER);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let entries = parse(&text).map_err(|e| format!("{LEDGER}:{}: {}", e.line, e.message))?;

    let mut ok = true;
    for p in problems(&entries) {
        eprintln!("error: {p}");
        ok = false;
    }

    println!("{} rules", entries.len());
    for (status, n) in counts(&entries) {
        println!("  {:<10} {n}", status.name());
    }
    let pending = entries
        .iter()
        .filter(|e| e.status == Status::Pending)
        .count();
    if pending > 0 && strict {
        eprintln!("error: {pending} rules are still pending");
        ok = false;
    }
    Ok(ok)
}

/// The melt release tag this binary was built at. The consumer CI image build sets `MELT_RELEASE_TAG` and
/// `MELT_RELEASE_COMMIT` (`ci/consumer.Dockerfile`), so `melt --version` there names the image's tag. A build from a
/// checkout sets neither and says `untagged`.
fn version_line() -> String {
    format!(
        "melt {} ({})",
        option_env!("MELT_RELEASE_TAG").unwrap_or("untagged"),
        option_env!("MELT_RELEASE_COMMIT").unwrap_or("unknown commit")
    )
}

fn main() -> ExitCode {
    // First, and on the raw arguments: a CCSD program owns the whole process, standard input included, and gives its
    // own answer to an argument that is not UTF-8.
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|word| word == "cred") {
        return cred::run(raw);
    }
    if let Some(code) = dev_run::line_client() {
        return code;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("{}", version_line());
            ExitCode::SUCCESS
        }
        Some("check") => {
            let strict = args.iter().any(|a| a == "--strict");
            let findings = arch::check_all(Path::new("."));
            for f in &findings {
                eprintln!("error: {f}");
            }
            match check(Path::new("."), strict) {
                Ok(true) if findings.is_empty() => ExitCode::SUCCESS,
                Ok(_) => ExitCode::from(1),
                Err(m) => {
                    eprintln!("error: {m}");
                    ExitCode::from(2)
                }
            }
        }
        Some("new") => run_new(&args[1..]),
        Some("lint-tests") => {
            let root = args.get(1).map(String::as_str).unwrap_or(".");
            if !Path::new(root).is_dir() {
                eprintln!("error: lint-tests directory does not exist: {root}");
                return ExitCode::from(2);
            }
            let found = melt_test::lint::scan(Path::new(root));
            for f in &found {
                eprintln!("error: test code holds a double: {f}");
            }
            if found.is_empty() {
                println!("lint-tests: no doubles");
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Some("fixtures") if args.get(1).map(String::as_str) == Some("record") => {
            // The live recording driver: one named request to a real endpoint, run only by an operator. The
            // credential comes from the file `--credential-file` names, never from the environment or argv.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            match melt_test::live::cli(&args[2..], now) {
                Ok(text) => {
                    print!("{text}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some("fixtures") if args.get(1).map(String::as_str) == Some("check") => {
            let dir = args.get(2).map(String::as_str).unwrap_or("tests/fixtures");
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let problems =
                melt_test::check_dir(Path::new(dir), now, melt_test::fixtures::MAX_AGE_DAYS);
            for p in &problems {
                eprintln!("error: {p}");
            }
            if problems.is_empty() {
                println!("fixtures: all current");
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Some("web-bundle") => match web_bundle::cli(&args[1..]) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(web_bundle::Failure::Refused(why)) => {
                eprintln!("refused: {why}");
                ExitCode::from(1)
            }
            Err(web_bundle::Failure::NotSigned(line)) => {
                eprintln!("{line}");
                ExitCode::from(1)
            }
            Err(web_bundle::Failure::Usage(m)) => {
                eprintln!("error: {m}");
                ExitCode::from(2)
            }
        },
        Some("init-host") => {
            // The words of the CCSD roles read nothing from standard input.
            if let Some(code) = init_host::cred_stage::cli(&args[1..]) {
                return code;
            }
            match init_host::cli(&args[1..], || std::io::read_to_string(std::io::stdin())) {
                Ok(text) => {
                    print!("{text}");
                    ExitCode::SUCCESS
                }
                Err(failure) => {
                    eprintln!("error: {}", failure.message);
                    ExitCode::from(failure.code)
                }
            }
        }
        Some("image") if args.get(1).map(String::as_str) == Some("verify") => {
            image::verify(&args[2..], std::env::var("TARGET_DIGEST").ok())
        }
        Some("image") => match image::cli(&args[1..]) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(2)
            }
        },
        Some("registry") => done(registry_serve::cli(&args[1..]), |()| {}),
        Some("dev")
            if matches!(
                args.get(1).map(String::as_str),
                Some("scan" | "private-keys")
            ) =>
        {
            dev_leak::cli(&args[1..])
        }
        Some("dev") if args.get(1).map(String::as_str) == Some("check-clean") => {
            dev_clean::cli(&args[2..])
        }
        Some("dev") => dev_run::cli(&args[1..]),
        Some("deploy") => match deploy::cli(&args[1..]) {
            Ok((code, text)) => {
                print!("{text}");
                ExitCode::from(code as u8)
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(2)
            }
        },
        Some("migrate") => {
            let env = |k: &str| std::env::var(k).ok();
            let read =
                |p: &str| std::fs::read_to_string(p).map_err(|e| format!("cannot read {p}: {e}"));
            let warn = |w: &str| eprintln!("{w}");
            match migrate_cmd::cli(&args[1..], &env, &read, &warn) {
                Ok(text) => {
                    print!("{text}");
                    ExitCode::SUCCESS
                }
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    ExitCode::from(code as u8)
                }
            }
        }
        Some("native-default-gate") => {
            // Reports the gate in front of the native default. It changes no default and reads no owner decision:
            // that stays open until canon records it (melt/docs/design/deploy.md, "Native default gate").
            let mut input = melt_runtime::native_default_gate::today();
            match args.get(1).map(String::as_str) {
                None => {}
                Some("--base") if args.len() == 3 => input.cutover_base = args[2].clone(),
                _ => return usage(),
            }
            let verdict = melt_runtime::native_default_gate::evaluate(&input);
            print!(
                "{}",
                melt_runtime::native_default_gate::report(&input, &verdict)
            );
            if verdict.accepted() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Some("prune") if args.get(1).map(String::as_str) == Some("report") => {
            use std::io::Read;
            let mut input = String::new();
            if std::io::stdin().read_to_string(&mut input).is_err() {
                eprintln!("error: could not read standard input");
                return ExitCode::from(2);
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            done(prune_cmd::cli(&args[2..], &input, now), |text| {
                print!("{text}")
            })
        }
        Some("telemetry") => {
            let config = melt_core::Config::from_env();
            let scopes: Vec<String> = std::env::var("MELT_OPERATOR_SCOPES")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            match telemetry_cmd::cli(&args[1..], &config, &scopes) {
                Ok((code, text)) => {
                    print!("{text}");
                    ExitCode::from(code)
                }
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    ExitCode::from(code)
                }
            }
        }
        Some("doctor") => {
            let root = args.get(1).map(String::as_str).unwrap_or(".");
            let found = doctor::check(Path::new(root), &doctor::path_dirs());
            let mut failed = false;
            for f in &found {
                match f.level {
                    doctor::Level::Error => {
                        failed = true;
                        eprintln!("error: {}", f.message)
                    }
                    doctor::Level::Warn => eprintln!("warn: {}", f.message),
                }
            }
            if failed {
                ExitCode::from(1)
            } else {
                println!("doctor: no errors");
                ExitCode::SUCCESS
            }
        }
        Some("new-upgrade") => match args.get(1) {
            Some(name) => done(runbook::new_upgrade(Path::new("."), name), |()| {
                println!("created runbooks/{name}.yaml")
            }),
            None => usage(),
        },
        Some("runbook") => match (args.get(1).map(String::as_str), args.get(2)) {
            (Some("validate"), Some(file)) => match runbook::validate_file(Path::new(file)) {
                Ok(()) => {
                    println!("{file}: valid");
                    ExitCode::SUCCESS
                }
                Err(problems) => {
                    for p in problems {
                        eprintln!("error: {p}");
                    }
                    ExitCode::from(1)
                }
            },
            (Some("emit"), Some(name)) => done(runbook::emit(name), |text| print!("{text}")),
            (Some("todo"), Some(id)) if args.len() == 3 => {
                eprintln!("runbook step {id} is a placeholder; set its MELT_CMD before running it");
                ExitCode::from(1)
            }
            (Some(sub @ ("step" | "gate" | "attest" | "proof" | "status")), _) => {
                run_runbook(sub, &args[2..])
            }
            _ => usage(),
        },
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: melt new <name> [--backend-only] [--ci github|forgectl] [--host-dir <dir>] | melt new --adopt <dir> [--name <name>] [--backend-only] [--ci github|forgectl] [--host-dir <dir>] | melt check [--strict] | melt cred [--settings FILE | --no-settings] [--show] ROLE [ARGS...] | melt init-host --cred-only|--cred-status|--cred-stop [--settings FILE] | melt init-host [--settings FILE] (--out DIR | --kms-ccsd-path PATH) [--ccsd-socket PATH] --owner-uid UID --admin-broker DB=ENDPOINT:SOCKET... [flags] | melt deploy [plan|status|stop|resume|backup|backup-worker|scheduler] <spec.yaml> | melt deploy import-compose|export-compose <file> | melt registry serve --listen ADDR --store DIR [--max-bytes N] | melt dev scan --root <dir> --secrets <dir> [--keep <path>]... | melt dev private-keys --root <dir> [--allow <file>] [--keep <path>]... | melt dev check-clean --base <dir> | melt dev run <spec.yaml> --relay <file> [--ccsd-policy <file>] [--init-host <dir>] [--first-admin <ccsd-path>=<file>] -- CHECK... | melt dev hold <spec.yaml> --relay <file> [--ccsd-policy <file>] [--init-host <dir>] [--first-admin <ccsd-path>=<file>] | melt dev up <spec.yaml> --root <dir> --relay <file> [--ccsd-policy <file>] [--init-host <dir>] [--first-admin <ccsd-path>=<file>] | melt dev stop <root> | melt dev check <spec.yaml> --relay <file> [--ccsd-policy <file>] [--init-host <dir>] [--first-admin <ccsd-path>=<file>] | melt dev status <root> | melt image build [flags] | melt image extend [flags] | melt image verify <layout-dir> | melt native-default-gate [--base SHA] | melt migrate schema|check|status [--file db/schema.json] | melt prune report --port N [flags] | melt doctor [dir] | melt lint-tests [dir] | melt fixtures check [dir] | melt fixtures record <name> --url URL --credential-file PATH [flags] | melt new-upgrade <name> | melt runbook validate <file> | melt runbook emit <name> | melt runbook todo <step-id> | melt runbook step|gate|attest|proof|status | melt web-bundle verify --bundle <dir> --trusted-key <file>... --env <name> --name <name> [--served-version <n>] | melt web-bundle sign --dist <dir> --out <dir> --env <name> --name <name> --version <n> --build-id <id> --git-sha <sha> --ccsd-socket <path> --key <signing key name> | melt telemetry top|findings|search|trace|explain|changes|metrics (see melt/docs/debugging.md)"
    );
    ExitCode::from(2)
}

/// Exit 0 after `ok` on success. Exit 2 with the error otherwise.
fn done<T>(r: Result<T, String>, ok: impl FnOnce(T)) -> ExitCode {
    match r {
        Ok(v) => {
            ok(v);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

/// `step`, `gate`, `attest`, `proof`, `status`. Exit codes come from the engine: 0 done, 1 failed, 2 blocked, 3 refused, 75 parked.
fn run_runbook(sub: &str, rest: &[String]) -> ExitCode {
    use std::io::IsTerminal;
    let mut args = vec![sub.to_string()];
    args.extend_from_slice(rest);
    let operator = runbook_run::Operator {
        id: std::env::var("MELT_OPERATOR").unwrap_or_default(),
        scopes: std::env::var("MELT_OPERATOR_SCOPES")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        human: std::io::stdin().is_terminal(),
    };
    match runbook_run::execute(&args, &|k| std::env::var(k).ok(), &operator) {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

/// Reads `--melt-git <url>`, and `--melt-tag <tag>` or `--melt-rev <sha>`, after the app name. With no pin flag the
/// default is `new::DEFAULT_MELT_TAG`. Anything else is refused.
fn new_source(rest: &[String]) -> Result<(new::MeltSource, new::CiMode), String> {
    let mut melt = new::MeltSource::default();
    let mut ci = new::CiMode::default();
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let slot = match flag.as_str() {
            "--ci" => {
                ci = new::CiMode::parse(it.next().ok_or("--ci needs a value")?)?;
                continue;
            }
            "--melt-git" => &mut melt.git,
            "--melt-tag" | "--melt-rev" => {
                let value = it.next().cloned().ok_or(format!("{flag} needs a value"))?;
                melt.pin = if flag == "--melt-tag" {
                    new::Pin::Tag(value)
                } else {
                    new::Pin::Rev(value)
                };
                continue;
            }
            other => return Err(format!("unknown option for melt new: {other}")),
        };
        *slot = it.next().cloned().ok_or(format!("{flag} needs a value"))?;
    }
    Ok((melt, ci))
}

/// The valid_name rule, quoted in every name error.
const NAME_RULE: &str =
    "name must be lowercase letters, digits, and dashes, starting with a letter";

/// `melt new` after its subcommand word, split into the scaffold options and the melt source flags.
#[derive(Debug, Default)]
struct NewArgs {
    name: Option<String>,
    adopt: Option<String>,
    app_name: Option<String>,
    backend_only: bool,
    host_dir: Option<String>,
    source: Vec<String>,
}

/// Reads `[<name>] [--adopt <dir>] [--name <name>] [--backend-only] [--host-dir <dir>]` and keeps the rest for `new_source`. A
/// positional name with `--adopt`, `--name` without `--adopt`, and neither a name nor `--adopt` are usage errors.
fn new_args(rest: &[String]) -> Result<NewArgs, String> {
    let mut out = NewArgs::default();
    let mut it = rest.iter().peekable();
    if let Some(first) = it.peek() {
        if !first.starts_with("--") {
            out.name = it.next().cloned();
        }
    }
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--backend-only" => out.backend_only = true,
            "--adopt" | "--name" | "--host-dir" => {
                let value = it.next().cloned().ok_or(format!("{flag} needs a value"))?;
                match flag.as_str() {
                    "--adopt" => out.adopt = Some(value),
                    "--name" => out.app_name = Some(value),
                    _ => out.host_dir = Some(value),
                }
            }
            _ => {
                out.source.push(flag.clone());
                if let Some(v) = it.next() {
                    out.source.push(v.clone());
                }
            }
        }
    }
    match (&out.name, &out.adopt) {
        (Some(name), Some(dir)) => Err(format!(
            "usage: give the app name {name:?} or --adopt {dir:?}, not both; with --adopt the name comes from the directory or --name"
        )),
        (_, None) if out.app_name.is_some() => {
            Err("usage: --name is only for --adopt; melt new <name> takes the name as its argument".into())
        }
        (None, None) => Err("usage: melt new <name> or melt new --adopt <dir>".into()),
        _ => Ok(out),
    }
}

/// `melt new`. Exit 0 on success, 2 on any usage, name, or write error.
fn run_new(rest: &[String]) -> ExitCode {
    let parsed = match new_args(rest) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let (melt, ci) = match new_source(&parsed.source) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    if ci == new::CiMode::Forgectl && new::consumer_ci_image(&melt).is_none() {
        eprintln!(
            "warning: no Melt consumer CI image is recorded for this melt pin, so .forgectl.yaml names no ci.image; \
             copy one from melt/docs/design/consumer-ci.md into the FROM of ci/Dockerfile and set ci.image to \
             'dockerfile:ci/Dockerfile:.' before forgectl runs CI"
        );
    }
    match (&parsed.name, &parsed.adopt) {
        (Some(name), _) => {
            if !new::valid_name(name) {
                eprintln!("error: {NAME_RULE}");
                return ExitCode::from(2);
            }
            let host_dir = match new_host_dir(parsed.host_dir.as_deref(), name) {
                Ok(d) => d,
                Err(code) => return code,
            };
            match new::generate_with(
                Path::new(name),
                name,
                &melt,
                parsed.backend_only,
                ci,
                &host_dir,
            ) {
                Ok(()) => {
                    println!("created {name}");
                    lock_new_app(Path::new(name));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(2)
                }
            }
        }
        (None, Some(dir)) => adopt(
            dir,
            parsed.app_name.as_deref(),
            &melt,
            parsed.backend_only,
            ci,
            parsed.host_dir.as_deref(),
        ),
        (None, None) => usage(),
    }
}

/// The host dir of the app `name` (`new::host_dir`), with `HOME` from the environment. A refusal is printed and
/// ends `melt new` with exit 2 before it writes any file.
fn new_host_dir(flag: Option<&str>, name: &str) -> Result<String, ExitCode> {
    new::host_dir(flag, std::env::var("HOME").ok().as_deref(), name).map_err(|e| {
        eprintln!("error: {e}");
        ExitCode::from(2)
    })
}

/// `melt new --adopt <dir>`: the name is `--name` or the directory's own name (`.` and a trailing slash resolve).
/// It writes no `Cargo.lock`: the adopted repo may hold its own, so the closing line tells the user to make one.
fn adopt(
    dir: &str,
    name: Option<&str>,
    melt: &new::MeltSource,
    backend_only: bool,
    ci: new::CiMode,
    host_dir: Option<&str>,
) -> ExitCode {
    let root = Path::new(dir);
    if !root.is_dir() {
        eprintln!("error: --adopt {dir}: not an existing directory");
        return ExitCode::from(2);
    }
    let name = match name {
        Some(n) => n.to_string(),
        None => match std::fs::canonicalize(root)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        {
            Some(n) => n,
            None => {
                eprintln!("error: --adopt {dir}: cannot read a directory name; pass --name");
                return ExitCode::from(2);
            }
        },
    };
    if !new::valid_name(&name) {
        eprintln!("error: app name `{name}` is invalid: {NAME_RULE}; pass --name <name>");
        return ExitCode::from(2);
    }
    let host_dir = match new_host_dir(host_dir, &name) {
        Ok(d) => d,
        Err(code) => return code,
    };
    match new::adopt(root, &name, melt, backend_only, ci, &host_dir) {
        Ok(skipped) => {
            println!("adopted {dir} as {name}");
            if !skipped.is_empty() {
                println!("skipped:");
                for p in &skipped {
                    println!("  {p}");
                }
            }
            println!("run `cargo generate-lockfile` in {dir} before a --locked build");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

/// Writes `Cargo.lock` so `cargo build --locked` works on a fresh app. A failure is a warning, never a failed scaffold.
fn lock_new_app(root: &Path) {
    let ok = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(root)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("warning: could not write Cargo.lock; run `cargo generate-lockfile` in the new app before a --locked build");
    }
}

#[cfg(test)]
mod tests {
    /// `melt new` flag parsing, named under `new::` so `cargo test -p melt-cli new::` runs it with the scaffold tests.
    #[test]
    fn version_names_the_release_tag_or_untagged() {
        let line = crate::version_line();
        let tag = option_env!("MELT_RELEASE_TAG").unwrap_or("untagged");
        assert!(line.starts_with(&format!("melt {tag} (")), "{line}");
    }

    mod new {
        use crate::{new, new_source};
        use std::path::{Path, PathBuf};

        fn args(a: &[&str]) -> Vec<String> {
            a.iter().map(|s| s.to_string()).collect()
        }

        fn scaffold(tag: &str, flags: &[&str]) -> PathBuf {
            let dir =
                std::env::temp_dir().join(format!("melt-new-flags-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let (melt, ci) = new_source(&args(flags)).unwrap();
            new::generate_with(
                &dir.join("demo"),
                "demo",
                &melt,
                false,
                ci,
                new::TEST_HOST_DIR,
            )
            .unwrap();
            dir
        }

        /// Every file under `root`, by relative path, with its bytes.
        fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
            let mut out = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        let bytes = std::fs::read(&path).unwrap();
                        out.push((path.strip_prefix(root).unwrap().to_path_buf(), bytes));
                    }
                }
            }
            out.sort();
            out
        }

        fn core_manifest(dir: &Path) -> String {
            std::fs::read_to_string(dir.join("demo/crates/core/Cargo.toml")).unwrap()
        }

        #[test]
        fn no_pin_flag_writes_the_default_tag() {
            let dir = scaffold("default", &[]);
            let core = core_manifest(&dir);
            assert!(
                core.contains(&format!("tag = \"{}\"", new::DEFAULT_MELT_TAG)),
                "{core}"
            );
            assert!(!core.contains(" rev = "), "{core}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn melt_rev_flag_writes_the_rev() {
            let sha = "a7ade13684579f5aca7bd4d5f0a122446f257c65";
            let dir = scaffold("rev", &["--melt-rev", sha]);
            let core = core_manifest(&dir);
            assert!(core.contains(&format!("rev = \"{sha}\"")), "{core}");
            assert!(!core.contains(" tag = "), "{core}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn melt_tag_flag_writes_the_tag() {
            let dir = scaffold("tag", &["--melt-tag", "melt/v99.0.0"]);
            let core = core_manifest(&dir);
            assert!(core.contains("tag = \"melt/v99.0.0\""), "{core}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn new_args_rules() {
            use crate::new_args;
            let a = new_args(&args(&["demo", "--backend-only", "--melt-rev", "abc"])).unwrap();
            assert_eq!(a.name.as_deref(), Some("demo"));
            assert!(a.backend_only);
            assert_eq!(a.source, args(&["--melt-rev", "abc"]));
            let a = new_args(&args(&["--adopt", "x", "--name", "beta"])).unwrap();
            assert_eq!(
                (a.adopt.as_deref(), a.app_name.as_deref()),
                (Some("x"), Some("beta"))
            );
            assert!(new_args(&args(&["demo", "--adopt", "x"])).is_err());
            assert!(new_args(&args(&["--name", "x"])).is_err());
            assert!(new_args(&args(&[])).is_err());
            assert!(new_args(&args(&["--adopt"])).is_err());
        }

        #[test]
        fn a_pin_flag_without_a_value_is_refused() {
            assert!(new_source(&args(&["--melt-rev"])).is_err());
            assert!(new_source(&args(&["--melt-tag"])).is_err());
        }

        /// No `--ci` and `--ci github` write byte-identical trees with the GitHub workflows, and doctor finds no error in
        /// either.
        #[test]
        fn no_ci_flag_and_ci_github_write_the_same_tree() {
            let plain = scaffold("ci-none", &[]);
            let github = scaffold("ci-github", &["--ci", "github"]);
            let (a, b) = (tree(&plain.join("demo")), tree(&github.join("demo")));
            assert!(!a.is_empty());
            assert!(a.iter().any(|(p, _)| p.starts_with(".github/workflows")
                && p.extension().is_some_and(|e| e == "yml")));
            assert!(a == b, "the two trees differ");
            for dir in [&plain, &github] {
                let bin = dir.join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                for t in ["git", "cargo", "docker"] {
                    std::fs::write(bin.join(t), "").unwrap();
                }
                let errors: Vec<String> = crate::doctor::check(&dir.join("demo"), &[bin])
                    .into_iter()
                    .filter(|f| f.level == crate::doctor::Level::Error)
                    .map(|f| f.message)
                    .collect();
                assert_eq!(errors, Vec::<String>::new(), "{}", dir.display());
            }
            let _ = std::fs::remove_dir_all(&plain);
            let _ = std::fs::remove_dir_all(&github);
        }

        #[test]
        fn the_ci_flag_takes_github_or_forgectl_only() {
            assert_eq!(
                new_source(&args(&["--ci", "forgectl"])).unwrap().1,
                new::CiMode::Forgectl
            );
            assert_eq!(new_source(&args(&[])).unwrap().1, new::CiMode::Github);
            assert!(new_source(&args(&["--ci", "bogus"])).is_err());
            assert!(new_source(&args(&["--ci"])).is_err());
        }
    }
}
