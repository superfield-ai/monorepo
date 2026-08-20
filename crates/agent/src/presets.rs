//! Ready-made vendor registrations for common headless agent CLIs.
//!
//! Presets are a convenience, not a required path — every preset is just a
//! `vendor register` the user could type themselves, and any field can be
//! overridden by registering the vendor manually.

use forge_core::{PromptDelivery, VendorOutput};

/// How much we actually know about a preset's invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// Flags confirmed against the vendor's own documentation.
    Verified,
    /// Best-effort defaults. Likely close, but confirm against the installed
    /// CLI — flags drift between versions, and a wrong flag surfaces as a
    /// spawn failure or an empty reply.
    Unverified,
}

pub struct Preset {
    pub id: &'static str,
    pub binary: &'static str,
    pub args: &'static [&'static str],
    pub prompt_delivery: PromptDelivery,
    /// `None` means plain text on stdout.
    pub json_field: Option<&'static str>,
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
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "claude",
        binary: "claude",
        // `--bare` skips hook/skill/plugin/MCP auto-discovery, which is what you
        // want for unattended runs. `-p` is print (headless) mode.
        args: &["--bare", "-p", "{prompt}", "--output-format", "json"],
        prompt_delivery: PromptDelivery::Arg,
        json_field: Some("result"),
        confidence: Confidence::Verified,
        note: "Claude Code. Needs ANTHROPIC_API_KEY under --bare. \
               Add --model/--allowedTools/--permission-mode as your setup requires.",
    },
    Preset {
        id: "codex",
        binary: "codex",
        args: &["exec", "{prompt}"],
        prompt_delivery: PromptDelivery::Arg,
        json_field: None,
        confidence: Confidence::Unverified,
        note: "OpenAI Codex CLI. `codex exec` is the non-interactive subcommand; \
               confirm against your installed version.",
    },
    Preset {
        id: "opencode",
        binary: "opencode",
        args: &["run", "{prompt}"],
        prompt_delivery: PromptDelivery::Arg,
        json_field: None,
        confidence: Confidence::Unverified,
        note: "OpenCode. `opencode run` is the non-interactive subcommand; \
               confirm against your installed version.",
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

    #[test]
    fn claude_preset_matches_the_documented_headless_form() {
        let p = find("claude").unwrap();
        assert_eq!(p.binary, "claude");
        assert!(p.args.contains(&"-p"), "print mode is what makes it headless");
        assert!(p.args.contains(&"--output-format"));
        assert_eq!(p.output(), VendorOutput::JsonField("result".to_string()));
        assert_eq!(p.confidence, Confidence::Verified);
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
