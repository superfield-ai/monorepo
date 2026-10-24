//! Reading rustc's argument vector far enough to decide whether an invocation
//! is cacheable and what its outputs are called. Anything it does not
//! understand makes the invocation a passthrough.

use std::ffi::OsString;
use std::path::PathBuf;

/// Flags whose value is the next argument (the `--flag=value` spelling is
/// handled separately).
const TAKES_VALUE: &[&str] = &[
    "--crate-name",
    "--crate-type",
    "--emit",
    "--out-dir",
    "--extern",
    "-L",
    "-C",
    "--cfg",
    "--check-cfg",
    "--edition",
    "--error-format",
    "--json",
    "--target",
    "--cap-lints",
    "-A",
    "-W",
    "-D",
    "-F",
    "--remap-path-prefix",
    "-l",
    "--sysroot",
    "-o",
    "--diagnostic-width",
    "--color",
    "--explain",
    "--print",
    "--allow",
    "--warn",
    "--deny",
    "--forbid",
    "-Z",
    "--codegen",
    "--env-set",
    "--force-warn",
    "--emit-metadata",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Cacheable(Box<Parsed>),
    /// Run rustc as asked; the reason is counted.
    Passthrough(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub crate_name: String,
    pub crate_types: Vec<String>,
    pub emit: Vec<String>,
    pub out_dir: PathBuf,
    pub extra_filename: String,
    pub input: String,
    /// `(name, path)`; the path is `None` for `--extern name` (the sysroot's).
    pub externs: Vec<(String, Option<PathBuf>)>,
    /// `-L native=DIR` / `-L all=DIR` / `-L DIR`: static libraries bundled in.
    pub native_dirs: Vec<PathBuf>,
    pub raw: Vec<String>,
}

fn s(a: &OsString) -> Option<&str> {
    a.to_str()
}

/// Split `--flag=value` into `(flag, value)`.
fn split_eq(a: &str) -> (&str, Option<&str>) {
    if a.starts_with("--") {
        if let Some((f, v)) = a.split_once('=') {
            return (f, Some(v));
        }
    }
    (a, None)
}

pub fn parse(args: &[OsString]) -> Verdict {
    let mut raw = Vec::with_capacity(args.len());
    for a in args {
        match s(a) {
            Some(x) => raw.push(x.to_string()),
            None => return Verdict::Passthrough("non-utf8-argument"),
        }
    }
    let mut crate_name = None;
    let mut crate_types = Vec::new();
    let mut emit: Vec<String> = Vec::new();
    let mut out_dir = None;
    let mut extra_filename = String::new();
    let mut input = None;
    let mut externs = Vec::new();
    let mut native_dirs = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let a = raw[i].as_str();
        if a == "-" {
            return Verdict::Passthrough("stdin-input");
        }
        if a == "-vV" || a == "-V" || a == "--version" || a == "--help" || a == "-h" {
            return Verdict::Passthrough("query");
        }
        if a == "--test" {
            return Verdict::Passthrough("test-harness");
        }
        if !a.starts_with('-') {
            if input.is_some() {
                return Verdict::Passthrough("several-inputs");
            }
            input = Some(a.to_string());
            i += 1;
            continue;
        }
        let (flag, inline) = split_eq(a);
        let (value, step) = if let Some(v) = inline {
            (Some(v.to_string()), 1)
        } else if TAKES_VALUE.contains(&flag) {
            match raw.get(i + 1) {
                Some(v) => (Some(v.clone()), 2),
                None => return Verdict::Passthrough("dangling-flag"),
            }
        } else if (flag.starts_with("-L") || flag.starts_with("-C") || flag.starts_with("-l"))
            && flag.len() > 2
        {
            // `-Lpath`, `-Copt-level=1`, `-lfoo`: value glued to the flag.
            (Some(flag[2..].to_string()), 1)
        } else {
            (None, 1)
        };
        let flag = if inline.is_none()
            && flag.len() > 2
            && !flag.starts_with("--")
            && value.is_some()
            && !TAKES_VALUE.contains(&flag)
        {
            &flag[..2]
        } else {
            flag
        };
        match (flag, value.as_deref()) {
            ("--crate-name", Some(v)) => crate_name = Some(v.to_string()),
            ("--crate-type", Some(v)) => crate_types.extend(v.split(',').map(str::to_string)),
            ("--emit", Some(v)) => emit.extend(v.split(',').map(str::to_string)),
            ("--out-dir", Some(v)) => out_dir = Some(PathBuf::from(v)),
            ("-o", _) => return Verdict::Passthrough("explicit-output"),
            ("--print", _) => return Verdict::Passthrough("query"),
            ("--explain", _) => return Verdict::Passthrough("query"),
            ("-C", Some(v)) => {
                if let Some(x) = v.strip_prefix("extra-filename=") {
                    extra_filename = x.to_string();
                } else if v.starts_with("incremental") {
                    return Verdict::Passthrough("incremental");
                } else if v.starts_with("linker")
                    || v.starts_with("link-arg")
                    || v.starts_with("link-args")
                {
                    // Linker flags only matter to the final link of an
                    // executable; for a library they cannot change the
                    // output, but keep them in the key via `raw`.
                }
            }
            ("--extern", Some(v)) => {
                if let Some((name, path)) = v.split_once('=') {
                    externs.push((name.to_string(), Some(PathBuf::from(path))));
                } else {
                    externs.push((v.to_string(), None));
                }
            }
            ("-L", Some(v)) => {
                let (kind, dir) = match v.split_once('=') {
                    Some((k, d)) => (k, d),
                    None => ("all", v),
                };
                match kind {
                    "dependency" | "crate" | "framework" => {}
                    "native" | "all" => native_dirs.push(PathBuf::from(dir)),
                    _ => return Verdict::Passthrough("unknown-search-kind"),
                }
            }
            _ => {}
        }
        i += step;
    }
    let Some(input) = input else {
        return Verdict::Passthrough("no-input");
    };
    let Some(crate_name) = crate_name else {
        return Verdict::Passthrough("no-crate-name");
    };
    let Some(out_dir) = out_dir else {
        return Verdict::Passthrough("no-out-dir");
    };
    if crate_types.is_empty() {
        return Verdict::Passthrough("crate-type-default-bin");
    }
    if !crate_types
        .iter()
        .all(|t| matches!(t.as_str(), "lib" | "rlib" | "proc-macro"))
    {
        return Verdict::Passthrough("executable-or-dynamic-crate-type");
    }
    if emit.is_empty() {
        return Verdict::Passthrough("no-emit");
    }
    if !emit
        .iter()
        .all(|e| matches!(e.as_str(), "dep-info" | "metadata" | "link"))
    {
        return Verdict::Passthrough("unsupported-emit");
    }
    if cfg!(not(any(target_os = "linux", target_os = "macos"))) {
        return Verdict::Passthrough("unsupported-platform");
    }
    Verdict::Cacheable(Box::new(Parsed {
        crate_name,
        crate_types,
        emit,
        out_dir,
        extra_filename,
        input,
        externs,
        native_dirs,
        raw,
    }))
}

impl Parsed {
    /// The files this invocation writes into `out_dir`, by the names cargo
    /// and rustc use on this platform.
    pub fn output_names(&self) -> Vec<String> {
        let stem = format!("{}{}", self.crate_name, self.extra_filename);
        let mut out = Vec::new();
        if self.emit.iter().any(|e| e == "link") {
            for t in &self.crate_types {
                match t.as_str() {
                    "lib" | "rlib" => out.push(format!("lib{stem}.rlib")),
                    "proc-macro" => out.push(format!(
                        "lib{stem}.{}",
                        if cfg!(target_os = "macos") {
                            "dylib"
                        } else {
                            "so"
                        }
                    )),
                    _ => {}
                }
            }
        }
        if self.emit.iter().any(|e| e == "metadata") {
            out.push(format!("lib{stem}.rmeta"));
        }
        if self.emit.iter().any(|e| e == "dep-info") {
            out.push(format!("{stem}.d"));
        }
        out.sort();
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    fn cargo_lib() -> Vec<OsString> {
        a(&[
            "--crate-name",
            "foo",
            "--edition=2021",
            "src/lib.rs",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "embed-bitcode=no",
            "-C",
            "debuginfo=2",
            "-C",
            "metadata=abc123",
            "-C",
            "extra-filename=-abc123",
            "--out-dir",
            "/workspace/target/debug/deps",
            "-L",
            "dependency=/workspace/target/debug/deps",
            "--extern",
            "bar=/workspace/target/debug/deps/libbar-1.rlib",
            "--cfg",
            "feature=\"x\"",
        ])
    }

    #[test]
    fn a_cargo_library_invocation_is_cacheable_and_names_its_outputs() {
        let Verdict::Cacheable(p) = parse(&cargo_lib()) else {
            panic!("not cacheable")
        };
        assert_eq!(p.crate_name, "foo");
        assert_eq!(p.input, "src/lib.rs");
        assert_eq!(p.extra_filename, "-abc123");
        assert_eq!(p.externs.len(), 1);
        assert_eq!(
            p.output_names(),
            vec!["foo-abc123.d", "libfoo-abc123.rlib", "libfoo-abc123.rmeta"]
        );
    }

    #[test]
    fn executables_tests_queries_and_unknowns_pass_through_with_a_reason() {
        let bin = a(&[
            "--crate-name",
            "x",
            "m.rs",
            "--crate-type",
            "bin",
            "--emit=link",
            "--out-dir",
            "/o",
        ]);
        assert_eq!(
            parse(&bin),
            Verdict::Passthrough("executable-or-dynamic-crate-type")
        );
        let mut test = cargo_lib();
        test.push("--test".into());
        assert_eq!(parse(&test), Verdict::Passthrough("test-harness"));
        assert_eq!(parse(&a(&["-vV"])), Verdict::Passthrough("query"));
        assert_eq!(
            parse(&a(&["-", "--crate-name", "___", "--print=file-names"])),
            Verdict::Passthrough("stdin-input")
        );
        let mut inc = cargo_lib();
        inc.extend(a(&["-C", "incremental=/t/inc"]));
        assert_eq!(parse(&inc), Verdict::Passthrough("incremental"));
        let mut obj = cargo_lib();
        obj.extend(a(&["--emit", "obj"]));
        assert_eq!(parse(&obj), Verdict::Passthrough("unsupported-emit"));
    }

    #[test]
    fn a_proc_macro_names_a_shared_object() {
        let mut v = a(&[
            "--crate-name",
            "m",
            "lib.rs",
            "--crate-type",
            "proc-macro",
            "--emit=dep-info,link",
            "-C",
            "extra-filename=-9",
            "--out-dir",
            "/o",
        ]);
        v.push("--extern".into());
        v.push("proc_macro".into());
        let Verdict::Cacheable(p) = parse(&v) else {
            panic!("not cacheable")
        };
        let ext = if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        };
        assert_eq!(
            p.output_names(),
            vec![format!("libm-9.{ext}"), "m-9.d".to_string()]
        );
    }
}
