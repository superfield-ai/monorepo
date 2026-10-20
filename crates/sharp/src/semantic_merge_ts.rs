//! Tier-1 semantic merge for TypeScript source files.
//!
//! The TypeScript analogue of [`crate::semantic_merge`]'s Rust path. Where the
//! Rust path consults rust-analyzer, this path drives the existing
//! [`crate::tsserver_bridge_client`] — spawning the `tsserver-bridge`
//! subprocess and using the TypeScript LanguageService (`findRenameLocations`)
//! to detect renamed top-level exports and to rewrite identifier references
//! without touching string literals or comments.
//!
//! Ports the rename-detection + rename-propagation core of the TypeScript
//! merge engine (`detectRenamesAcrossTrees` + `replaceIdentifierAst` for the
//! `ts` branch, in `sharp/apps/client/src/merge/index.ts` and
//! `semantic/symbols.ts`).
//!
//! # Algorithm
//!
//! 1. **Rename detection** — for each `.ts`/`.tsx` file changed in `ours`
//!    relative to `base`, call `analyze` to get the renamed top-level exports.
//! 2. **Rename propagation** — apply the union of detected renames to every
//!    file in `theirs` via `apply` (LanguageService-driven, so imports,
//!    re-exports, type references, and JSX usage are handled; string literals
//!    are not).
//! 3. **Textual baseline** — run the same minimal 3-way text merge used by the
//!    Rust path on (base, ours, rename-propagated-theirs).
//!
//! 4. **Pre-merge hooks** — when [`TsMergeOptions::workspace_root`] is set, the
//!    merged tree is materialized into a scratch directory and the project's
//!    `.sharp/hooks/pre-merge/*` run against it ([`crate::hooks`]). A veto is
//!    [`SharpError::HookVeto`] (`crates/sharp/docs/hooks.md`).
//!
//! Unlike the Rust path there is no `cargo check` compile gate here — there is
//! no equivalent in-process TypeScript type-check available to a pure library
//! crate, and adding one is out of scope. The bridge's LanguageService still
//! guarantees rename edits are syntactically sound, and a project that wants
//! `tsc --noEmit` installs it as a pre-merge hook.
//!
//! §architecture.md — Sharp subsystem (Tier-1 TypeScript semantic merge)

use crate::error::SharpError;
use crate::semantic_merge::{three_way_merge, FileVersion, MergeResult};
use crate::tsserver_bridge_client::{TsRename, TsserverBridgeClient, TsserverBridgeClientOptions};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Options for [`semantic_merge_ts`].
#[derive(Debug, Clone, Default)]
pub struct TsMergeOptions {
    /// Options forwarded to the tsserver-bridge client (runtime, script path,
    /// timeout). Defaults locate `bun`/`node` and the bundled bridge script.
    pub bridge: TsserverBridgeClientOptions,
    /// Workspace root whose `.sharp/hooks/pre-merge/` gate the merged tree.
    /// `None` skips the hooks.
    pub workspace_root: Option<PathBuf>,
}

/// `true` when `path` is a TypeScript source file the bridge can analyze.
pub fn is_typescript_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts") | Some("tsx")
    )
}

/// Perform a Tier-1 semantic merge of `ours`/`theirs` over `base` for
/// TypeScript files, using the tsserver-bridge for rename detection and
/// propagation.
///
/// Mirrors [`crate::semantic_merge::semantic_merge_rust`] in shape: returns the
/// merged [`MergeResult`] (files + detected renames as
/// [`crate::semantic_merge::DetectedRename`]-free TS renames recorded on the
/// result via the textual merge). The detected renames are returned so callers
/// can log them.
pub async fn semantic_merge_ts(
    base: &[FileVersion],
    ours: &[FileVersion],
    theirs: &[FileVersion],
    opts: &TsMergeOptions,
) -> Result<TsMergeResult, SharpError> {
    let base_map: HashMap<&Path, &str> = base
        .iter()
        .map(|f| (f.path.as_path(), f.content.as_str()))
        .collect();
    let ours_map: HashMap<&Path, &str> = ours
        .iter()
        .map(|f| (f.path.as_path(), f.content.as_str()))
        .collect();
    let theirs_map: HashMap<&Path, &str> = theirs
        .iter()
        .map(|f| (f.path.as_path(), f.content.as_str()))
        .collect();

    let all_paths: HashSet<&Path> = base_map
        .keys()
        .chain(ours_map.keys())
        .chain(theirs_map.keys())
        .copied()
        .collect();

    // Step 1: rename detection over TS files changed in `ours`.
    let mut client = TsserverBridgeClient::new(opts.bridge.clone())?;
    client.start().await?;

    let mut detected: Vec<TsRename> = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let detect_result =
        detect_renames(&mut client, ours, &base_map, &mut detected, &mut seen).await;

    // Step 2: apply detected renames to each `theirs` file.
    let apply_result = if detect_result.is_ok() {
        apply_renames(&mut client, &theirs_map, &all_paths, &detected).await
    } else {
        Ok(HashMap::new())
    };

    // Always stop the bridge, regardless of outcome.
    let _ = client.stop().await;

    detect_result?;
    let updated_theirs = apply_result?;

    // Step 3: 3-way textual merge per path.
    let mut merged_files: Vec<FileVersion> = Vec::new();
    for path in &all_paths {
        let base_text = base_map.get(path).copied().unwrap_or("");
        let ours_text = ours_map.get(path).copied().unwrap_or("");
        let theirs_text = updated_theirs
            .get(*path)
            .map(String::as_str)
            .or_else(|| theirs_map.get(path).copied())
            .unwrap_or("");
        let merged = three_way_merge(base_text, ours_text, theirs_text);
        merged_files.push(FileVersion {
            path: PathBuf::from(path),
            content: merged,
        });
    }
    merged_files.sort_by(|a, b| a.path.cmp(&b.path));

    // Step 4: the pre-merge hooks veto the merged tree.
    if let Some(workspace_root) = &opts.workspace_root {
        let tree = merged_files
            .iter()
            .map(|f| (f.path.to_string_lossy().into_owned(), f.content.clone()))
            .collect();
        let context = serde_json::json!({
            "event": "pre-merge",
            "workspaceRoot": workspace_root.display().to_string(),
        })
        .to_string();
        crate::hooks::run_pre_merge_hooks_on_tree(workspace_root, &tree, Some(context)).await?;
    }

    Ok(TsMergeResult {
        result: MergeResult {
            files: merged_files,
            renames: Vec::new(),
        },
        ts_renames: detected,
    })
}

/// Result of a TypeScript semantic merge.
#[derive(Debug, Clone)]
pub struct TsMergeResult {
    /// The merged files. (`renames` on the inner [`MergeResult`] is empty: TS
    /// renames are reported separately as [`Self::ts_renames`], which carry the
    /// bridge's `old_name`/`new_name`/`kind` rather than RA location sets.)
    pub result: MergeResult,
    /// The renames detected by the tsserver-bridge and propagated into theirs.
    pub ts_renames: Vec<TsRename>,
}

async fn detect_renames(
    client: &mut TsserverBridgeClient,
    ours: &[FileVersion],
    base_map: &HashMap<&Path, &str>,
    detected: &mut Vec<TsRename>,
    seen: &mut HashSet<(String, String, String)>,
) -> Result<(), SharpError> {
    for file in ours {
        if !is_typescript_path(&file.path) {
            continue;
        }
        let base_content = base_map.get(file.path.as_path()).copied().unwrap_or("");
        if base_content == file.content.as_str() {
            continue; // unchanged on our side
        }
        let renames = client.analyze(base_content, &file.content).await?;
        for r in renames {
            let key = (r.kind.clone(), r.old_name.clone(), r.new_name.clone());
            if seen.insert(key) {
                detected.push(r);
            }
        }
    }
    Ok(())
}

async fn apply_renames(
    client: &mut TsserverBridgeClient,
    theirs_map: &HashMap<&Path, &str>,
    all_paths: &HashSet<&Path>,
    detected: &[TsRename],
) -> Result<HashMap<PathBuf, String>, SharpError> {
    let mut out: HashMap<PathBuf, String> = HashMap::new();
    if detected.is_empty() {
        return Ok(out);
    }
    for path in all_paths {
        if !is_typescript_path(path) {
            continue;
        }
        let Some(content) = theirs_map.get(path).copied() else {
            continue;
        };
        let applied = client.apply(content, detected).await?;
        if applied.changed {
            out.insert(PathBuf::from(path), applied.content);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_typescript_paths() {
        assert!(is_typescript_path(Path::new("a/b.ts")));
        assert!(is_typescript_path(Path::new("a/b.tsx")));
        assert!(!is_typescript_path(Path::new("a/b.rs")));
        assert!(!is_typescript_path(Path::new("a/b")));
    }

    /// Find `bun` on `PATH`, prove it runs, and prove the bridge's `typescript`
    /// package resolves from `ts-bridge/` with no download. Panics by name
    /// otherwise. The CI image installs bun at the version `ci/bun.version`
    /// pins, and `typescript` at the version `ts-bridge/bun.lock` pins under
    /// `NODE_PATH`.
    fn require_bun_with_typescript() -> PathBuf {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Some(bun) = std::env::split_paths(&path)
            .map(|dir| dir.join("bun"))
            .find(|p| p.is_file())
        else {
            panic!(
                "required tool `bun` is not on PATH; install the version ci/bun.version pins \
                 (the CI image does this at build time)"
            );
        };
        let bridge_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ts-bridge");
        // `require.resolve` under `-e` exits 0 even when nothing resolves, so
        // the probe asks `Bun.resolveSync` from the bridge's own directory.
        let probe = format!(
            "Bun.resolveSync('typescript', {:?})",
            bridge_dir.display().to_string()
        );
        let out = std::process::Command::new(&bun)
            .args(["--no-install", "--print", &probe])
            .output()
            .unwrap_or_else(|e| {
                panic!("required tool `bun` at {} does not run: {e}", bun.display())
            });
        assert!(
            out.status.success(),
            "required package `typescript` does not resolve from {} without a download: {}; \
             run `bun install --frozen-lockfile` there, or set NODE_PATH to a node_modules \
             that holds it (the CI image sets NODE_PATH at build time)",
            bridge_dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        bun
    }

    /// Full bridge round-trip through `bun` and the tsserver-bridge script.
    /// Fails by name when `bun` or its `typescript` package is missing.
    #[tokio::test]
    async fn merge_propagates_rename() {
        let bun = require_bun_with_typescript();
        let base = vec![
            FileVersion {
                path: PathBuf::from("mod.ts"),
                content: "export function greet() {}".into(),
            },
            FileVersion {
                path: PathBuf::from("use.ts"),
                content: "import { greet } from './mod'; greet();".into(),
            },
        ];
        let ours = vec![
            FileVersion {
                path: PathBuf::from("mod.ts"),
                content: "export function hello() {}".into(),
            },
            FileVersion {
                path: PathBuf::from("use.ts"),
                content: "import { greet } from './mod'; greet();".into(),
            },
        ];
        let theirs = base.clone();
        let opts = TsMergeOptions {
            bridge: TsserverBridgeClientOptions {
                runtime: Some(bun),
                ..TsserverBridgeClientOptions::default()
            },
            workspace_root: None,
        };
        let res = semantic_merge_ts(&base, &ours, &theirs, &opts)
            .await
            .unwrap();
        assert!(!res.ts_renames.is_empty());
    }

    /// A pre-merge hook that rejects the merged tree vetoes the TypeScript
    /// merge with its own reason. The hook reads the merged `use.ts` from its
    /// working directory, so it sees the candidate tree, not the workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn vetoing_hook_refuses_the_merge() {
        use std::os::unix::fs::PermissionsExt;
        let bun = require_bun_with_typescript();
        let ws = tempfile::tempdir().unwrap();
        let dir = ws.path().join(".sharp/hooks/pre-merge");
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("no-hello");
        std::fs::write(
            &hook,
            "#!/bin/sh\nif grep -q hello use.ts; then echo 'hello is banned' 1>&2; exit 1; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let file = |p: &str, c: &str| FileVersion {
            path: PathBuf::from(p),
            content: c.into(),
        };
        let base = vec![
            file("mod.ts", "export function greet() {}"),
            file("use.ts", "import { greet } from './mod'; greet();"),
        ];
        let ours = vec![
            file("mod.ts", "export function hello() {}"),
            file("use.ts", "import { hello } from './mod'; hello();"),
        ];
        let theirs = base.clone();
        let opts = TsMergeOptions {
            bridge: TsserverBridgeClientOptions {
                runtime: Some(bun),
                ..TsserverBridgeClientOptions::default()
            },
            workspace_root: Some(ws.path().to_path_buf()),
        };
        match semantic_merge_ts(&base, &ours, &theirs, &opts).await {
            Err(SharpError::HookVeto { hook, reason }) => {
                assert!(hook.ends_with("no-hello"), "hook: {hook}");
                assert!(reason.contains("hello is banned"), "reason: {reason}");
            }
            other => panic!("expected HookVeto, got {other:?}"),
        }
    }
}
