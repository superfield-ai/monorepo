//! The deterministic assembler.

use std::collections::BTreeSet;
use std::fmt;

use crate::digest::{sha256_hex, sha256_parts};
use crate::manifest::{
    BudgetReport, Bundle, BundleItem, Item, Manifest, OmitReason, Omitted, Provenance,
    SelectionReason, Truncation, Trust,
};
use crate::policy::{self, PathDenied};
use crate::request::{AssembleRequest, Budget};
use crate::source::{self, ContentSource, ReadOutcome};
use crate::POLICY_VERSION;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The source could not be opened or read (git failure, io error).
    Source(String),
    /// A required instruction root is missing or denied. Never silently
    /// dropped from the hierarchy.
    RequiredContextMissing { path: String, reason: OmitReason },
    /// The instruction hierarchy alone exceeds the budget. `missing` names
    /// the required items that do not fit, in precedence order.
    RequiredContextOverflow {
        budget_tokens: u64,
        required_tokens_estimate: u64,
        missing: Vec<String>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Source(detail) => write!(f, "source error: {detail}"),
            Error::RequiredContextMissing { path, reason } => {
                write!(f, "required context {path} unavailable: {reason:?}")
            }
            Error::RequiredContextOverflow {
                budget_tokens,
                required_tokens_estimate,
                missing,
            } => write!(
                f,
                "required instructions need ~{required_tokens_estimate} tokens, budget is {budget_tokens}; missing: {}",
                missing.join(", ")
            ),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembled {
    pub manifest: Manifest,
    pub bundle: Bundle,
}

/// Cache key over every input that changes the output. Any component change
/// yields a different key.
pub fn cache_key(
    source_digest: &str,
    task_id: &str,
    task_revision: &str,
    request_digest: &str,
    policy_version: &str,
    budget: &Budget,
) -> String {
    let budget_json = serde_json::to_vec(budget).expect("budget serializes");
    sha256_parts(&[
        ("source_digest", source_digest.as_bytes()),
        ("task_id", task_id.as_bytes()),
        ("task_revision", task_revision.as_bytes()),
        ("request_digest", request_digest.as_bytes()),
        ("policy_version", policy_version.as_bytes()),
        ("budget", &budget_json),
    ])
}

struct Candidate {
    path: String,
    reason: SelectionReason,
    required: bool,
}

struct Loaded {
    path: String,
    reason: SelectionReason,
    provenance: Provenance,
    mutable: bool,
    trust: Trust,
    content: String,
}

/// Assemble a manifest and bundle. See the crate docs for the contract.
///
/// The content comes from `request.source`, which needs the `harness` feature: a committed revision
/// is read through `git` and a working tree from the file system. A caller that links the library
/// without it supplies the content through [`assemble_from`].
pub fn assemble(request: &AssembleRequest) -> Result<Assembled, Error> {
    let mut snapshot_roots: BTreeSet<String> = BTreeSet::new();
    for root in &request.source_roots {
        snapshot_roots.insert(policy::normalize(root).unwrap_or_default());
    }
    for root in &request.instruction_roots {
        if let Ok(normalized) = policy::normalize(&root.path) {
            snapshot_roots.insert(normalized);
        }
    }
    let snapshot_roots: Vec<String> = snapshot_roots.into_iter().collect();
    let opened = source::open(&request.source, &snapshot_roots).map_err(Error::Source)?;
    assemble_from(request, &opened)
}

/// Assemble from content the caller supplies. `request.source` is not read: it still takes part in
/// the request digest, and the cache key covers `content.source_digest()`. The selection, trust,
/// budget and manifest are those of [`assemble`], byte for byte, for the same content.
pub fn assemble_from(
    request: &AssembleRequest,
    content: &dyn ContentSource,
) -> Result<Assembled, Error> {
    let budget = &request.budget;
    let mut globs: Vec<String> = policy::default_secret_globs()
        .into_iter()
        .map(String::from)
        .collect();
    globs.extend(request.deny_globs.iter().cloned());

    let opened = content;
    let data_trust = if opened.mutable() {
        Trust::WorkingTreeMutable
    } else {
        Trust::RetrievedData
    };

    let mut candidates = Vec::new();
    for (index, root) in request.instruction_roots.iter().enumerate() {
        candidates.push(Candidate {
            path: root.path.clone(),
            reason: SelectionReason::InstructionRoot {
                precedence: index as u32,
            },
            required: root.required,
        });
    }
    for path in &request.task.touchpoints {
        candidates.push(Candidate {
            path: path.clone(),
            reason: SelectionReason::DeclaredTouchpoint,
            required: false,
        });
    }
    for path in &request.task.tests {
        candidates.push(Candidate {
            path: path.clone(),
            reason: SelectionReason::RelevantTest,
            required: false,
        });
    }

    let mut omitted = Vec::new();
    let mut instructions: Vec<Loaded> = Vec::new();
    let mut retrieved: Vec<Loaded> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for candidate in candidates {
        let is_instruction = matches!(candidate.reason, SelectionReason::InstructionRoot { .. });
        let outcome = load(opened, &candidate, &request.source_roots, &globs, &mut seen);
        match outcome {
            Ok(content) => {
                let loaded = Loaded {
                    path: policy::normalize(&candidate.path).unwrap_or(candidate.path),
                    reason: candidate.reason,
                    provenance: opened.provenance(),
                    mutable: opened.mutable(),
                    trust: if is_instruction {
                        Trust::Instruction
                    } else {
                        data_trust
                    },
                    content,
                };
                if is_instruction {
                    instructions.push(loaded);
                } else {
                    retrieved.push(loaded);
                }
            }
            Err(Omission::Skip(reason)) if candidate.required => {
                return Err(Error::RequiredContextMissing {
                    path: candidate.path,
                    reason,
                });
            }
            Err(Omission::Skip(reason)) => omitted.push(Omitted {
                path: candidate.path,
                reason_selected: candidate.reason,
                omitted_because: reason,
            }),
            Err(Omission::Fatal(detail)) => return Err(Error::Source(detail)),
        }
    }

    // The task spec sits after the declared instruction roots: it is an
    // instruction, but a repository instruction file with higher precedence
    // still wins conflicts.
    instructions.push(Loaded {
        path: format!("task://{}", request.task.id),
        reason: SelectionReason::TaskSpec,
        provenance: Provenance::Caller {
            revision: request.task.revision.clone(),
        },
        mutable: false,
        trust: Trust::Instruction,
        content: request.task.text.clone(),
    });

    let mut used = 0u64;
    let mut missing = Vec::new();
    for loaded in &instructions {
        let tokens = budget.estimate_tokens(loaded.content.len() as u64);
        used += tokens;
        if used > budget.max_tokens {
            missing.push(loaded.path.clone());
        }
    }
    let instruction_tokens = used;
    if !missing.is_empty() {
        return Err(Error::RequiredContextOverflow {
            budget_tokens: budget.max_tokens,
            required_tokens_estimate: instruction_tokens,
            missing,
        });
    }

    let mut items = Vec::new();
    let mut bundle = Vec::new();
    for loaded in instructions {
        push_item(&mut items, &mut bundle, budget, loaded, None);
    }
    for loaded in retrieved {
        let remaining = budget.max_tokens.saturating_sub(used);
        let full_bytes = loaded.content.len() as u64;
        let full_tokens = budget.estimate_tokens(full_bytes);
        if full_tokens <= remaining {
            used += full_tokens;
            push_item(&mut items, &mut bundle, budget, loaded, None);
            continue;
        }
        let keep = char_boundary(&loaded.content, budget.bytes_for_tokens(remaining) as usize);
        if keep == 0 {
            omitted.push(Omitted {
                path: loaded.path,
                reason_selected: loaded.reason,
                omitted_because: OmitReason::BudgetExhausted,
            });
            continue;
        }
        let truncation = Truncation {
            original_bytes: full_bytes,
            kept_bytes: keep as u64,
            original_tokens_estimate: full_tokens,
            kept_tokens_estimate: budget.estimate_tokens(keep as u64),
        };
        used += truncation.kept_tokens_estimate;
        push_item(&mut items, &mut bundle, budget, loaded, Some(truncation));
    }

    let request_digest = sha256_hex(&serde_json::to_vec(request).expect("request serializes"));
    let key = cache_key(
        &opened.source_digest(),
        &request.task.id,
        &request.task.revision,
        &request_digest,
        POLICY_VERSION,
        budget,
    );
    let manifest = Manifest {
        policy_version: POLICY_VERSION.to_string(),
        cache_key: key,
        task_id: request.task.id.clone(),
        task_revision: request.task.revision.clone(),
        source_digest: opened.source_digest(),
        source: opened.provenance(),
        token_counts_are_estimates: true,
        budget: BudgetReport {
            max_tokens: budget.max_tokens,
            tokenizer: budget.tokenizer.name.clone(),
            bytes_per_token: budget.tokenizer.bytes_per_token,
            used_tokens_estimate: used,
            instruction_tokens_estimate: instruction_tokens,
        },
        items,
        omitted,
    };
    Ok(Assembled {
        manifest,
        bundle: Bundle { items: bundle },
    })
}

enum Omission {
    Skip(OmitReason),
    Fatal(String),
}

fn load(
    opened: &dyn ContentSource,
    candidate: &Candidate,
    source_roots: &[String],
    globs: &[String],
    seen: &mut BTreeSet<String>,
) -> Result<String, Omission> {
    let is_instruction = matches!(candidate.reason, SelectionReason::InstructionRoot { .. });
    let normalized = policy::normalize(&candidate.path).map_err(denied)?;
    if !seen.insert(normalized.clone()) {
        return Err(Omission::Skip(OmitReason::Duplicate));
    }
    if !is_instruction && !policy::within_roots(&normalized, source_roots) {
        return Err(Omission::Skip(OmitReason::OutsideSourceRoots));
    }
    if let Some(pattern) = policy::secret_match(&normalized, globs) {
        return Err(Omission::Skip(OmitReason::SecretPattern {
            pattern: pattern.to_string(),
        }));
    }
    match opened.read(&normalized).map_err(Omission::Fatal)? {
        ReadOutcome::Missing => Err(Omission::Skip(OmitReason::Missing)),
        ReadOutcome::NotRegularFile => Err(Omission::Skip(OmitReason::NotRegularFile)),
        ReadOutcome::Denied(d) => Err(denied(d)),
        ReadOutcome::Content(bytes) => {
            String::from_utf8(bytes).map_err(|_| Omission::Skip(OmitReason::NotUtf8))
        }
    }
}

fn denied(d: PathDenied) -> Omission {
    Omission::Skip(OmitReason::PathDenied {
        detail: d.to_string(),
    })
}

fn push_item(
    items: &mut Vec<Item>,
    bundle: &mut Vec<BundleItem>,
    budget: &Budget,
    loaded: Loaded,
    truncation: Option<Truncation>,
) {
    let ordinal = items.len() as u32;
    let content_digest = sha256_hex(loaded.content.as_bytes());
    let content = match &truncation {
        Some(t) => loaded.content[..t.kept_bytes as usize].to_string(),
        None => loaded.content,
    };
    let bytes = content.len() as u64;
    items.push(Item {
        ordinal,
        path: loaded.path.clone(),
        content_digest,
        provenance: loaded.provenance,
        reason: loaded.reason,
        trust: loaded.trust,
        mutable: loaded.mutable,
        bytes,
        tokens_estimate: budget.estimate_tokens(bytes),
        truncation,
    });
    bundle.push(BundleItem {
        ordinal,
        path: loaded.path,
        trust: loaded.trust,
        content,
    });
}

fn char_boundary(text: &str, max: usize) -> usize {
    let mut cut = max.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}
