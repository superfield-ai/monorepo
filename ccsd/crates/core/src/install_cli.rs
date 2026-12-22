//! `ccsd-ctl install plan` and `ccsd-ctl install check` (ADR 0030).
//!
//! In its own module because `programs/ccsd_ctl.rs` is near the source line ceiling.
//! `plan` prints the operator's root commands and runs none. `check` reads the
//! real host as the invoking user and exits non-zero when a control fails.

use crate::install::{self, HostFacts, RealFacts, Spec};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "install plan --core-user NAME --service-user NAME --store-dir DIR \
--socket PATH [--ccsd PATH] | install check --service-uid UID --store-dir DIR --socket PATH \
[--audit-shipper-bin PATH]";

/// Why a command failed: a usage error (exit 2) or a failed control (exit 1).
pub enum Failure {
    Usage(String),
    Controls(String),
}

fn flags(args: &[String]) -> Result<BTreeMap<String, String>, Failure> {
    let mut m = BTreeMap::new();
    let mut it = args.iter();
    while let Some(k) = it.next() {
        let v = it
            .next()
            .ok_or_else(|| Failure::Usage(format!("{k} needs a value")))?;
        m.insert(k.clone(), v.clone());
    }
    Ok(m)
}

/// Runs `install plan` or `install check`. `args` follow the word `install`.
pub fn run(args: &[String]) -> Result<(), Failure> {
    let Some((verb, rest)) = args.split_first() else {
        return Err(Failure::Usage("install needs plan or check".into()));
    };
    let f = flags(rest)?;
    let need = |k: &str| {
        f.get(k)
            .cloned()
            .ok_or_else(|| Failure::Usage(format!("{k} is required")))
    };
    match verb.as_str() {
        "plan" => {
            let ccsd = f
                .get("--ccsd")
                .cloned()
                .unwrap_or_else(|| "/usr/libexec/ccsd/ccsd".into());
            print!(
                "{}",
                install::plan(
                    &need("--core-user")?,
                    &need("--service-user")?,
                    Path::new(&need("--store-dir")?),
                    Path::new(&need("--socket")?),
                    Path::new(&ccsd),
                )
            );
            Ok(())
        }
        "check" => {
            let service_uid: u32 = need("--service-uid")?
                .parse()
                .map_err(|_| Failure::Usage("--service-uid must be a number".into()))?;
            let spec = Spec {
                core_uid: RealFacts.euid(),
                service_uid,
                store_dir: PathBuf::from(need("--store-dir")?),
                socket: std::path::absolute(need("--socket")?)
                    .map_err(|e| Failure::Usage(e.to_string()))?,
                // The audit shipper ccsd runs: named, or next to this program.
                programs: f
                    .get("--audit-shipper-bin")
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::current_exe()
                            .ok()
                            .map(|me| me.with_file_name("ccsd-audit-shipper"))
                    })
                    .into_iter()
                    .collect(),
            };
            // ccsd makes itself non-dumpable at hardened start, so check that state.
            install::make_non_dumpable();
            let o = install::check(&spec, &RealFacts);
            print!("{}", install::report(&o));
            let n = o.iter().filter(|c| c.failed.is_some()).count();
            if n == 0 {
                Ok(())
            } else {
                Err(Failure::Controls(format!(
                    "install check: {n} control(s) failed"
                )))
            }
        }
        other => Err(Failure::Usage(format!("unknown install command {other:?}"))),
    }
}
