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
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "claude",
        binary: "claude",
        // `-p` is print (headless) mode. Deliberately no `--bare`: that skips
        // hook/skill/plugin/MCP discovery but requires ANTHROPIC_API_KEY, so it
        // breaks the common OAuth login. Add it yourself for API-key setups.
        args: &["-p", "{prompt}", "--output-format", "json"],
        prompt_delivery: PromptDelivery::Arg,
        json_field: Some("result"),
        error_field: Some("is_error"),
        confidence: Confidence::Verified,
        note: "Claude Code. Add --model/--allowedTools/--permission-mode as your setup needs, \
               or --bare (needs ANTHROPIC_API_KEY) to skip hook/plugin/MCP discovery.",
    },
    Preset {
        id: "codex",
        binary: "codex",
        // `--skip-git-repo-check` keeps it usable outside a git repo. All the
        // session chrome goes to stderr, so stdout is just the final message.
        args: &["exec", "--skip-git-repo-check", "{prompt}"],
        prompt_delivery: PromptDelivery::Arg,
        json_field: None,
        error_field: None,
        confidence: Confidence::PartiallyVerified,
        note: "OpenAI Codex CLI. Confirmed: `exec` is non-interactive, banner/logs go to stderr, \
               and failures exit non-zero. A successful reply was not observed (usage limit), so \
               confirm stdout carries only the final message. Note --json emits JSONL events, not \
               one object — do not point --output json at it. Add -s/--sandbox as your policy needs.",
    },
    Preset {
        id: "opencode",
        binary: "opencode",
        // `--auto` approves permissions unattended; without it a run can block.
        args: &["run", "--auto", "{prompt}"],
        prompt_delivery: PromptDelivery::Arg,
        json_field: None,
        error_field: None,
        confidence: Confidence::Verified,
        note: "OpenCode. Verified: stdout is exactly the reply, logs go to stderr. \
               --auto auto-approves permissions (dangerous but needed unattended); \
               drop it if you want approval prompts. --format json emits JSONL events, not one object.",
    },
];

pub fn find(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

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
    fn claude_preset_matches_the_verified_headless_form() {
        let p = find("claude").unwrap();
        assert_eq!(p.binary, "claude");
        assert!(p.args.contains(&"-p"), "print mode is what makes it headless");
        assert_eq!(p.output(), VendorOutput::JsonField("result".to_string()));
        assert_eq!(p.error_field(), Some("is_error".to_string()));
        // --bare would break OAuth logins; it is documented, not defaulted.
        assert!(!p.args.contains(&"--bare"));
    }

    #[test]
    fn opencode_preset_auto_approves_for_unattended_runs() {
        let p = find("opencode").unwrap();
        assert_eq!(p.args, &["run", "--auto", "{prompt}"]);
        assert_eq!(p.output(), VendorOutput::Text);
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
