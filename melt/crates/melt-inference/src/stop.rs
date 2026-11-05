//! Why the model stopped, typed. Each adapter maps its provider's word onto [`StopReason`], so an app matches a
//! variant, never a vendor string. A refusal is [`StopReason::Refused`] for a single call and for a batch item alike.
//! A word the adapter does not know is [`StopReason::Other`] with the raw string. The mapping per adapter is in
//! `melt/docs/design/inference.md`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The output hit the request's `max_output_tokens`.
    MaxTokens,
    /// The output reached a stop sequence.
    StopSequence,
    /// The model stopped to call a tool.
    ToolUse,
    /// The model declined to answer. The completion's text, if any, is the provider's explanation.
    Refused,
    /// A provider word this adapter does not map, carried verbatim.
    Other(String),
}

impl StopReason {
    /// The Messages-shaped wire's `stop_reason` word, as the reference adapter reads it.
    pub fn from_messages(word: &str) -> StopReason {
        match word {
            "end_turn" => StopReason::EndTurn,
            "max_tokens" => StopReason::MaxTokens,
            "stop_sequence" => StopReason::StopSequence,
            "tool_use" => StopReason::ToolUse,
            "refusal" => StopReason::Refused,
            other => StopReason::Other(other.to_string()),
        }
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, StopReason::Refused)
    }
}
