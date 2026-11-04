//! Ready-made vendor registrations for common headless agent CLIs.
//!
//! Presets are a convenience, not a required path — every preset is just a
//! `vendor register` the user could type themselves, and any field can be
//! overridden by registering the vendor manually.
//!
//! Each preset records how thoroughly its invocation was actually checked; see
//! [`Confidence`]. Flags drift between CLI versions, so a preset is a starting
//! point, not a guarantee.

use forge_core::{PromptDelivery, VendorOutput};

/// How thoroughly a preset's invocation has been checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// Run against the real CLI: the reply was extracted correctly end to end.
    Verified,
    /// The subcommand and output plumbing were checked against the real CLI,
    /// but a successful reply could not be observed (e.g. the account was out
    /// of credits). The shape is right; confirm on your own setup.
    PartiallyVerified,
    /// Best-effort defaults, never run. Confirm against your installed CLI.
    Unverified,
}

impl Confidence {
    pub fn label(&self) -> &'static str {
        match self {
            Confidence::Verified => "verified",
            Confidence::PartiallyVerified => "partly verified",
            Confidence::Unverified => "UNVERIFIED",
        }
    }
}

pub struct Preset {
    pub id: &'static str,
    pub binary: &'static str,
    pub args: &'static [&'static str],
    pub prompt_delivery: PromptDelivery,
    /// `None` means plain text on stdout.
    pub json_field: Option<&'static str>,
    /// Top-level JSON boolean that means "this run failed", checked in addition
    /// to the exit code.
    pub error_field: Option<&'static str>,
    /// Top-level JSON field reporting cost in USD, if this vendor's CLI
    /// reports one — feeds a flow's `--budget-usd`. `None` when unknown or
    /// unsupported; a budget stays enforceable on tokens/dollars set by other
    /// means, it just won't self-populate spend for this vendor.
    pub usage_cost_field: Option<&'static str>,
    pub confidence: Confidence,
    pub note: &'static str,
}

impl Preset {
    pub fn args(&self) -> Vec<String> {
        self.args.iter().map(|s| s.to_string()).collect()
    }

    pub fn output(&self) -> VendorOutput {
        match self.json_field {
            Some(f) => VendorOutput::JsonField(f.to_string()),
            None => VendorOutput::Text,
        }
    }

    pub fn error_field(&self) -> Option<String> {
        self.error_field.map(|f| f.to_string())
    }

    pub fn usage_cost_field(&self) -> Option<String> {
        self.usage_cost_field.map(|f| f.to_string())
    }
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "claude",
        binary: "claude",
        // `-p` is print (headless) mode. With no positional prompt argument,
        // it reads the prompt from stdin instead — confirmed by an actual
        // run (`echo "..." | claude -p --output-format json`), not just
        // documentation: argv is visible to any other process on the host
        // via the process table (`ps`, /proc), which a prompt carrying task
        // or repo context should not be. Deliberately no `--bare`: that
        // skips hook/skill/plugin/MCP discovery but requires
        // ANTHROPIC_API_KEY, so it breaks the common OAuth login. Add it
        // yourself for API-key setups.
        args: &["-p", "--output-format", "json"],
        prompt_delivery: PromptDelivery::Stdin,
        json_field: Some("result"),
        error_field: Some("is_error"),
        // Claude Code's `-p --output-format json` envelope exposes a
        // top-level `total_cost_usd` alongside the reply.
        usage_cost_field: Some("total_cost_usd"),
        confidence: Confidence::Verified,
        note: "Claude Code. BILLS YOUR ACCOUNT — there is no free tier; pin --model to control cost. \
               Prompt is delivered on stdin, not argv, so it will not appear in `ps`/process listings. \
               Add --allowedTools/--permission-mode as your setup needs, or --bare \
               (needs ANTHROPIC_API_KEY) to skip hook/plugin/MCP discovery.",
    },
    Preset {
        id: "codex",
        binary: "codex",
        // `--skip-git-repo-check` keeps it usable outside a git repo. All the
        // session chrome goes to stderr, so stdout is just the final message.
        // `codex exec --help` documents the prompt argument explicitly:
        // "If not provided as an argument..., instructions are read from
        // stdin" — omitting it (rather than passing `-`) is the plain form
        // of that. Moved off argv so the prompt is not visible in `ps`/
        // process listings on the host. `-c features.plugins=false` stops the
        // `git fetch` of github.com/openai/plugins.git codex 0.166 starts on
        // every run (see [`CODEX_NO_PLUGIN_FETCH`]).
        args: &["exec", "--skip-git-repo-check", "-c", "features.plugins=false"],
        prompt_delivery: PromptDelivery::Stdin,
        json_field: None,
        error_field: None,
        usage_cost_field: None,
        confidence: Confidence::PartiallyVerified,
        note: "OpenAI Codex CLI. BILLS YOUR ACCOUNT. Confirmed: `exec` is non-interactive, banner/logs go to stderr, \
               and failures exit non-zero; stdin delivery is documented behavior (`codex exec --help`), not \
               guessed. A successful reply was not observed (usage limit), so \
               confirm stdout carries only the final message. Note --json emits JSONL events, not \
               one object — do not point --output json at it. Add -s/--sandbox as your policy needs.",
    },
    Preset {
        id: "opencode",
        // The model is pinned, and pinned to a free one on the `opencode/`
        // (Zen) provider. Two separate reasons:
        //
        //  - Leaving the model out used whatever the account default happened
        //    to be. That default rotates and has been a paid model, so adopting
        //    this preset could bill you without your having chosen anything.
        //  - Every free model lives under `opencode/`; nothing under
        //    `opencode-go/` is free, and a Go model is billed.
        //
        // Keep any replacement on `opencode/` and `-free`. Override with
        // `vendor register` if you deliberately want a paid model.
        args: &["run", "--auto", "-m", "opencode/nemotron-3.5-lightning-free"],
        binary: "opencode",
        // `opencode run`'s help does not document stdin delivery the way
        // claude/codex's do — its `message` positional just defaults to an
        // empty array, nothing more. Confirmed by an actual run instead:
        // `echo "..." | opencode run --auto -m ...` with no message argument
        // reads and answers the piped prompt correctly.
        prompt_delivery: PromptDelivery::Stdin,
        json_field: None,
        error_field: None,
        usage_cost_field: None,
        confidence: Confidence::Verified,
        note: "OpenCode, pinned to a free model. No API key needed for free models. \
               Prompt is delivered on stdin, not argv, so it will not appear in `ps`/process listings. \
               --auto auto-approves permissions (dangerous but needed unattended); \
               drop it if you want approval prompts. --format json emits JSONL events, not one object.",
    },
];

/// The login profile an agent CLI (harness) declares, if any
/// (`sandboxed-cli-login`). Keyed on the harness, not the vendor id: a vendor
/// registered as `claude-sd` runs the `claude` harness and so gets this
/// profile, with its own login chosen by [`crate::credentials`].
///
/// The owner decided workctl uses the vendor CLI login and never API tokens,
/// so each harness declares the one credential file its CLI reads, the
/// variables that would bypass the login, and the hosts it talks to.
pub fn auth_profile(harness: &str) -> Option<forge_sandbox::AuthProfile> {
    match harness {
        "claude" => Some(forge_sandbox::AuthProfile {
            vendor: "claude".into(),
            credential_paths: vec![".claude/.credentials.json".into()],
            api_key_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()],
            egress_hosts: vec![
                "api.anthropic.com".into(),
                "console.anthropic.com".into(),
                "platform.claude.com".into(),
            ],
            expiry_json_path: vec!["claudeAiOauth".into(), "expiresAt".into()],
            login_hint: "Run `claude` on the host, sign in with /login, then retry.".into(),
            // Resolved per host by `crate::credentials::auth_profile_for`:
            // the config file, `$CLAUDE_CONFIG_DIR`, then `~/.claude`.
            host_credential_files: Vec::new(),
            // The fixed config dir inside the login HOME, set by the
            // credential resolution so the CLI reads the mounted file.
            container_env: Vec::new(),
            source_note: String::new(),
        }),
        // Codex keeps its ChatGPT login in `$CODEX_HOME/auth.json`. The file
        // is mounted read-only under the login HOME, and `CODEX_HOME` points
        // the CLI at that directory. Its token expiry is not read here, so an
        // expired login is reported by the CLI itself.
        "codex" => Some(forge_sandbox::AuthProfile {
            vendor: "codex".into(),
            credential_paths: vec![".codex/auth.json".into()],
            api_key_env: vec!["OPENAI_API_KEY".into()],
            egress_hosts: vec![
                "api.openai.com".into(),
                "auth.openai.com".into(),
                "chatgpt.com".into(),
            ],
            expiry_json_path: Vec::new(),
            login_hint: "Run `codex login` on the host, then retry.".into(),
            host_credential_files: Vec::new(),
            container_env: Vec::new(),
            source_note: String::new(),
        }),
        _ => None,
    }
}

/// `workctl-native-vendor-login-profiles`: the login profile the NATIVE agent sandbox runs a harness with when
/// the harness needs no account. Only opencode and codex have one: each ran a scripted turn in the native job
/// against a keyless loopback model service (`crates/fastenv/tests/wire_vendor_cli.rs` in the monorepo, the vendor
/// table in `docs/architecture.md`). The profile has no credential file, so there is no login to deliver, and no
/// egress host, so the job needs no CONNECT host and the empty list is settled. The environment is what the
/// conformance suite gave each vendor: every config, data and cache directory inside the private login home, and
/// the vendor's own updater off. Every API key variable stays listed, so a set key is refused as `raw-key-client`.
/// claude and agy have none: claude needs a real login (its own profile), agy needs a real account and has no
/// base-URL setting. Docker never uses this profile. The profile carries no argv: a codex turn on it still gets
/// `-c features.plugins=false` from [`harness_args`], so it starts no plugin fetch (`CODEX_NO_PLUGIN_FETCH`).
pub fn native_keyless_profile(harness: &str) -> Option<forge_sandbox::AuthProfile> {
    let home = forge_sandbox::LOGIN_HOME;
    let (api_key_env, env): (&[&str], Vec<(String, String)>) = match harness {
        "opencode" => (
            &["OPENCODE_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"],
            vec![
                ("XDG_CONFIG_HOME".into(), format!("{home}/.config")),
                ("XDG_DATA_HOME".into(), format!("{home}/.local/share")),
                ("XDG_CACHE_HOME".into(), format!("{home}/.cache")),
                ("XDG_STATE_HOME".into(), format!("{home}/.local/state")),
                ("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into()),
            ],
        ),
        "codex" => (
            &["OPENAI_API_KEY"],
            vec![("CODEX_HOME".into(), format!("{home}/.codex"))],
        ),
        _ => return None,
    };
    Some(forge_sandbox::AuthProfile {
        vendor: harness.into(),
        credential_paths: Vec::new(),
        api_key_env: api_key_env.iter().map(|s| s.to_string()).collect(),
        egress_hosts: Vec::new(),
        expiry_json_path: Vec::new(),
        login_hint: String::new(),
        host_credential_files: Vec::new(),
        container_env: env,
        source_note: String::new(),
    })
}

/// `codex-native-profile-disables-plugin-fetch`: codex 0.166 starts a background `git fetch` of
/// github.com/openai/plugins.git into `CODEX_HOME/.tmp` on every run unless `features.plugins=false`. With no
/// egress it fails, with egress it is an undeclared network call, and the git can outlive codex as an orphan. No
/// turn ctl runs needs a codex plugin, so every codex argv forge-agent builds carries this override: the `codex`
/// preset lists it, and [`harness_args`] adds it to any codex registration that lacks it, which covers a turn
/// run on [`native_keyless_profile`], on a login profile, on Docker or unsandboxed.
pub const CODEX_NO_PLUGIN_FETCH: &[&str] = &["-c", "features.plugins=false"];

/// The arguments every run of `harness` must carry, whatever its registration says.
pub fn harness_required_args(harness: &str) -> &'static [&'static str] {
    match harness {
        "codex" => CODEX_NO_PLUGIN_FETCH,
        _ => &[],
    }
}

/// `args` with [`harness_required_args`] added when they are not already there as a consecutive run. They go after
/// a leading `exec` (where the `codex` preset and the conformance suite put them), else first, so a positional
/// prompt or a `--` never swallows them.
pub fn harness_args(harness: &str, mut args: Vec<String>) -> Vec<String> {
    let required = harness_required_args(harness);
    if required.is_empty()
        || args
            .windows(required.len())
            .any(|w| w.iter().zip(required).all(|(a, r)| a == r))
    {
        return args;
    }
    let at = usize::from(args.first().is_some_and(|a| a == "exec"));
    args.splice(at..at, required.iter().map(|s| s.to_string()));
    args
}

pub fn find(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

#[cfg(test)]
#[path = "presets_tests.rs"]
mod stand_in_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_addressable_by_id() {
        assert!(find("claude").is_some());
        assert!(find("no-such-vendor").is_none());
    }

    /// Arg-delivery presets must carry the placeholder, or registration rejects them.
    #[test]
    fn arg_delivery_presets_carry_a_prompt_placeholder() {
        for p in PRESETS {
            if p.prompt_delivery == PromptDelivery::Arg {
                assert!(
                    p.args.iter().any(|a| a.contains(crate::PROMPT_PLACEHOLDER)),
                    "preset {} takes its prompt as an arg but has no {{prompt}}",
                    p.id
                );
            }
        }
    }

    /// A prompt on argv is visible to any other process on the host through
    /// the process table (`ps`, /proc) — a real exposure for prompts that
    /// carry task or repo context. All three shipped presets moved to stdin
    /// once each vendor's actual stdin support was confirmed (claude/codex by
    /// a real invocation or documented CLI behavior, opencode by a real
    /// invocation — see the notes on each Preset). This pins that state so a
    /// future edit reverting one to Arg has to do so deliberately.
    #[test]
    fn no_shipped_preset_delivers_its_prompt_via_argv() {
        for p in PRESETS {
            assert_eq!(
                p.prompt_delivery,
                PromptDelivery::Stdin,
                "preset {} delivers its prompt via argv, exposing it in `ps`/process listings",
                p.id
            );
        }
    }

    /// `PromptDelivery::Stdin` args are used verbatim with no substitution
    /// (see `render_args` in `crates/agent/src/lib.rs`) — a leftover
    /// `{prompt}` token in a stdin-delivery preset's static args would be
    /// passed to the vendor as a literal, meaningless argument rather than
    /// being replaced.
    #[test]
    fn stdin_delivery_presets_have_no_leftover_prompt_placeholder() {
        for p in PRESETS {
            if p.prompt_delivery == PromptDelivery::Stdin {
                assert!(
                    !p.args.iter().any(|a| a.contains(crate::PROMPT_PLACEHOLDER)),
                    "preset {} delivers its prompt via stdin but still has a literal {{prompt}} in args",
                    p.id
                );
            }
        }
    }

    /// An error field only makes sense when the output is JSON to read it from.
    #[test]
    fn error_fields_only_appear_on_json_presets() {
        for p in PRESETS {
            if p.error_field.is_some() {
                assert!(
                    p.json_field.is_some(),
                    "preset {} declares an error field but returns plain text",
                    p.id
                );
            }
        }
    }

    #[test]
    fn claude_egress_plan_hosts_equal_the_declared_profile_hosts() {
        let profile = auth_profile("claude").unwrap();
        let declared: Vec<String> = [
            "api.anthropic.com",
            "console.anthropic.com",
            "platform.claude.com",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(profile.egress_hosts, declared);
        let tmp = std::env::temp_dir().join(format!("forge-preset-egress-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join(".claude")).unwrap();
        std::fs::write(tmp.join(".claude/.credentials.json"), "{}").unwrap();
        let plan = forge_sandbox::egress::EgressPlan {
            policy_digest: "d".into(),
            proxy: "172.30.0.2:3128".parse().unwrap(),
            dns: "172.30.0.3".parse().unwrap(),
        };
        let cfg = forge_core::SandboxConfig {
            image: "alpine:3".into(),
            network: "forge-egress".into(),
            ..forge_core::SandboxConfig::default()
        };
        let none = |_: &str| None;
        assert!(forge_sandbox::apply_login_profile_confined(
            &cfg,
            &profile,
            &tmp,
            &none,
            1,
            Some(&plan),
            &declared
        )
        .is_ok());
        let mut broader = declared.clone();
        broader.push("example.com".into());
        assert!(forge_sandbox::apply_login_profile_confined(
            &cfg,
            &profile,
            &tmp,
            &none,
            1,
            Some(&plan),
            &broader
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn claude_preset_matches_the_verified_headless_form() {
        let p = find("claude").unwrap();
        assert_eq!(p.binary, "claude");
        assert!(
            p.args.contains(&"-p"),
            "print mode is what makes it headless"
        );
        assert_eq!(p.output(), VendorOutput::JsonField("result".to_string()));
        assert_eq!(p.error_field(), Some("is_error".to_string()));
        assert_eq!(p.usage_cost_field(), Some("total_cost_usd".to_string()));
        // --bare would break OAuth logins; it is documented, not defaulted.
        assert!(!p.args.contains(&"--bare"));
    }

    #[test]
    fn opencode_preset_auto_approves_for_unattended_runs() {
        let p = find("opencode").unwrap();
        assert!(
            p.args.contains(&"--auto"),
            "unattended runs must not block on approval"
        );
        assert_eq!(p.output(), VendorOutput::Text);
    }

    /// An unpinned model meant "whatever the account default is" — a default
    /// that rotates and has been a paid model, so the preset could bill someone
    /// who never chose a model. Free models exist only on the `opencode/` (Zen)
    /// provider; nothing under `opencode-go/` is free.
    #[test]
    fn opencode_preset_pins_a_free_zen_model() {
        let p = find("opencode").unwrap();
        let at = p
            .args
            .iter()
            .position(|a| *a == "-m")
            .expect("the model must be pinned, not left to the account default");
        let model = p.args[at + 1];
        assert!(
            model.starts_with("opencode/"),
            "must be a Zen model; `opencode-go/` has no free models: {}",
            model
        );
        assert!(model.ends_with("-free"), "must be a free model: {}", model);
    }

    #[test]
    fn codex_preset_uses_the_exec_subcommand() {
        let p = find("codex").unwrap();
        assert_eq!(p.args[0], "exec");
        // --json is JSONL, so text is the correct reading of stdout.
        assert_eq!(p.output(), VendorOutput::Text);
    }

    #[test]
    fn preset_ids_are_unique() {
        let mut ids: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        let count = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), count, "preset ids must be unique");
    }
}
