//! The one place plan files are turned into text and back.
//!
//! Everything the store writes goes through [`emit`] and everything it reads
//! goes through [`parse`], so the on-disk shape of the ledger is decided by
//! exactly two functions and one options constructor. That matters more here
//! than it usually would: these files are the ledger, they are reviewed in
//! `git diff`, and they are hand-edited. A silent change in the emitter's
//! defaults would re-render all 62 of them at once and bury a real change in
//! the noise, so [`serializer_options`] is pinned field by field and
//! [`serializer_options_are_pinned`] fails if upstream moves any of them.
//!
//! Two rules shape the output, and they pull against each other:
//!
//! 1. **Every string scalar is quoted.** A plan file is full of values a YAML
//!    reader would otherwise retype for us — `no` and `on` become booleans,
//!    `007` and `1.10` become numbers, an empty value becomes null. Quoting
//!    all of them removes the whole class.
//! 2. **Prose reads as prose.** A multi-line problem statement rendered as
//!    `"line1\nline2"` is not reviewable.
//!
//! serde-saphyr cannot do both automatically: `quote_all` and auto-selected
//! block scalars are mutually exclusive by construction (`ser/serializer.rs`
//! skips block styles entirely when `quote_all` is on). So rule 1 is the
//! global setting and rule 2 is opt-in per field, via [`prose`], which wraps
//! the value in `LitString` — the one path that forces literal block style
//! regardless of `quote_all` — and only when the value actually contains a
//! newline. A one-line acceptance criterion stays a one-line quoted scalar.

use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_saphyr::{Options, SerializerOptions};

/// The serializer settings every plan file is rendered with.
///
/// Constructed through `ser_options!` rather than a struct literal because
/// `SerializerOptions` is `#[non_exhaustive]`: the macro starts from
/// `Default::default()` and applies the overrides, which is the only way to
/// build one from outside the crate and the form upstream documents as stable.
///
/// The two that are load-bearing rather than cosmetic:
///
/// - `prefer_block_scalars: false`. At the upstream default of `true`, any
///   single-line string over 80 characters auto-converts to a folded `>-`
///   block re-wrapped at 80 columns — 246 of this repo's 1,340 live strings.
///   A one-word edit then re-flows every following line, which is the opposite
///   of a reviewable diff, and a folded block is the one style a human editor
///   silently breaks by over-indenting a continuation line.
/// - `yaml_12: false`. Turning it on adopts YAML 1.2 rules, under which
///   `yes`/`no`/`on`/`off`/`y`/`n` are no longer boolean spellings and so no
///   longer need quoting — which defeats half the point of `quote_all`.
///
/// `min_fold_chars`, `folded_wrap_chars` and `comment_position` are left at
/// their defaults and pinned anyway: the first two only gate `FoldStr`, which
/// this module never emits, and the third only affects `Commented`, which it
/// never emits either. Pinning them costs nothing and makes the test a
/// complete statement of the format.
pub fn serializer_options() -> SerializerOptions {
    serde_saphyr::ser_options! {
        quote_all: true,
        prefer_block_scalars: false,
        empty_as_braces: true,
        compact_list_indent: true,
        tagged_enums: false,
        anchor_generator: None,
        indent_step: 2,
        yaml_12: false,
    }
}

/// The reader settings every plan file is parsed with.
///
/// Deliberately stricter than the defaults, because these files are
/// hand-edited and a plan file that means something other than what its author
/// read is worse than one that refuses to load:
///
/// - duplicate keys are an error (already the upstream default; pinned here so
///   it stays one),
/// - merge keys (`<<`) are an error rather than being expanded — nothing this
///   module writes uses them, so one in a file is a mistake, and expanding it
///   silently would let a value come from somewhere the reader cannot see,
/// - alias replay is bounded well below the upstream defaults, since the
///   writer emits no anchors at all (`anchor_generator: None` and no wrapper
///   that would introduce one), so any alias here is hand-written,
/// - `strict_booleans` accepts only `true`/`false` as booleans, matching the
///   writer, which never emits a YAML 1.1 spelling.
///
/// `with_snippet` stays at its default `true`: it is what produces the caret
/// diagram that [`parse`] passes through untouched.
pub fn reader_options() -> Options {
    serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
        merge_keys: serde_saphyr::MergeKeyPolicy::Error,
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 1_024,
            max_replay_stack_depth: 8,
            max_alias_expansions_per_anchor: 16,
        },
        strict_booleans: true,
    }
}

/// Render one plan file, and verify it by reading it back before returning it.
///
/// The read-back is not a debug assertion — it runs on every file on every
/// write. It costs roughly 0.6 ms for the whole store and it is the only thing
/// standing between an emitter bug and a silently mangled ledger. When it
/// fails, the caller gets an `Err` and nothing has been written yet, because
/// the whole store is rendered before any file is touched.
///
/// `T: PartialEq` is what makes the check meaningful; `T: DeserializeOwned` is
/// what makes it possible. Both are cheap to satisfy — every plan-file type is
/// a plain derived struct.
pub fn emit<T>(value: &T) -> Result<String, String>
where
    T: Serialize + DeserializeOwned + PartialEq,
{
    let text = serde_saphyr::to_string_with_options(value, serializer_options())
        .map_err(|e| format!("could not render YAML: {}", e))?;
    let read_back: T = parse(&text).map_err(|e| {
        format!(
            "rendered YAML does not parse back — refusing to write it.\n{}",
            e
        )
    })?;
    if &read_back != value {
        return Err(
            "rendered YAML parses back to a different value — refusing to write it. \
             This is an emitter bug, not a bad input; the rendered text was:\n"
                .to_string()
                + &text,
        );
    }
    Ok(text)
}

/// Parse one plan file.
///
/// serde-saphyr's `Error` renders an annotate-snippets caret diagram naming
/// the line, the column and the offending token. That diagram is the whole
/// value of hand-editable files, so it is surfaced **verbatim** — do not wrap
/// it in a `format!("YAML parse error: {e}")` the way `crates/flow/src/parse.rs`
/// does, which collapses it onto one line. Callers that know the file name add
/// it as a line of their own above this string.
pub fn parse<T>(text: &str) -> Result<T, String>
where
    T: DeserializeOwned,
{
    serde_saphyr::from_str_with_options(text, reader_options()).map_err(|e| e.to_string())
}

/// The reader settings for a *version probe*, and nothing else.
///
/// As permissive as this parser gets, which is the exact opposite of
/// [`reader_options`] and deliberately so. The strict options exist to protect
/// the meaning of a file this build is about to *use*; a probe is not using
/// the file, it is asking the one question that decides whether this build is
/// entitled to have an opinion about it at all — "which format version is
/// this?".
///
/// Probing with the strict options got that backwards. Merge keys, duplicate
/// keys, YAML 1.1 booleans and unbounded aliases are all things a v2 writer
/// may legitimately emit and this reader refuses, so a newer file using any of
/// them failed the probe, and a failed probe is reported as corruption at
/// *our* version — refusing the whole plan, every untouched entity in it
/// included. Establishing the version first is what lets such a file be
/// skipped as unreadable-newer, which is what criterion 7 asks for.
///
/// `with_snippet: false` because nothing surfaces this reader's errors: a
/// probe that fails is not a diagnostic, it is a shrug, and the diagnostic a
/// human sees always comes from the typed read that follows.
pub fn probe_options() -> Options {
    serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
        with_snippet: false,
    }
}

/// Parse with [`probe_options`]. Only for the version probe — everything this
/// module hands to the rest of the store goes through [`parse`].
pub fn parse_leniently<T>(text: &str) -> Result<T, String>
where
    T: DeserializeOwned,
{
    serde_saphyr::from_str_with_options(text, probe_options()).map_err(|e| e.to_string())
}

/// `serialize_with` for a prose field: a block scalar when the value has more
/// than one line, an ordinary quoted scalar when it does not.
///
/// `LitString` is the only wrapper that forces literal (`|`) block style with
/// no length gate — `FoldStr`'s `min_fold_chars` threshold does not apply to
/// it — so the choice made here is the choice that reaches the file. The
/// condition is what keeps a one-line acceptance criterion on one line instead
/// of turning it into a two-line `|-` block; an empty value takes the same
/// branch and emits `''`, never a block header with no body.
///
/// Values a literal block cannot hold — a carriage return, most notably — fall
/// back to a double-quoted scalar inside the serializer, which round-trips
/// them exactly. There is no post-emit clean-up pass over block bodies: one
/// was written, tested, and proven to corrupt a value whose interior line is
/// nothing but spaces. `git diff --check` noise from indent-only lines is
/// handled instead by the plan repo's local `core.whitespace -blank-at-eol`.
pub fn prose<S>(value: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if value.contains('\n') {
        serde_saphyr::LitString(value.to_string()).serialize(serializer)
    } else {
        // `quote_all` makes this a quoted scalar, never a bare one.
        serializer.serialize_str(value)
    }
}

/// `serialize_with` for a list of prose values — `acceptance_criteria` and
/// `test_plan` — applying [`prose`] element by element.
pub fn prose_list<S>(values: &[String], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(values.len()))?;
    for value in values {
        // A newtype over `&str` is the only way to route an element through
        // `prose`: `serialize_with` applies to the field, not to its items.
        seq.serialize_element(&Prose(value))?;
    }
    seq.end()
}

/// The element adapter [`prose_list`] serialises through. Private: the two
/// public helpers are the whole interface.
struct Prose<'a>(&'a str);

impl Serialize for Prose<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        prose(self.0, serializer)
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_saphyr::CommentPosition;

    /// Every string field is a value a YAML reader would otherwise retype, or
    /// refuse to read, if it were emitted bare. The corpus is synthetic on
    /// purpose: the live ledger contains zero bare `no`/`yes`/`on`/`off`, zero
    /// tabs and zero carriage returns, so real data does not exercise the
    /// quoting rule at all.
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Hazards {
        h_no: String,
        h_yes: String,
        h_on: String,
        h_off: String,
        h_y: String,
        h_n: String,
        h_null: String,
        h_tilde: String,
        h_true: String,
        h_version: String,
        h_octal_ish: String,
        h_underscored: String,
        h_hex: String,
        h_inf: String,
        h_nan: String,
        h_empty: String,
        h_merge: String,
        h_doc_start: String,
        h_leading_space: String,
        h_trailing_space: String,
        h_colon: String,
        h_hash: String,
    }

    fn hazards() -> Hazards {
        Hazards {
            h_no: "no".to_string(),
            h_yes: "yes".to_string(),
            h_on: "on".to_string(),
            h_off: "off".to_string(),
            h_y: "y".to_string(),
            h_n: "n".to_string(),
            h_null: "null".to_string(),
            h_tilde: "~".to_string(),
            h_true: "true".to_string(),
            h_version: "1.10".to_string(),
            h_octal_ish: "007".to_string(),
            h_underscored: "1_000".to_string(),
            h_hex: "0x1f".to_string(),
            h_inf: ".inf".to_string(),
            h_nan: "NaN".to_string(),
            h_empty: String::new(),
            h_merge: "<<".to_string(),
            h_doc_start: "---".to_string(),
            h_leading_space: " leading".to_string(),
            h_trailing_space: "trailing ".to_string(),
            h_colon: "a: b".to_string(),
            h_hash: "#c".to_string(),
        }
    }

    #[test]
    fn serializer_options_are_pinned() {
        let o = serializer_options();
        assert!(o.quote_all, "every string scalar must be quoted");
        assert!(
            !o.prefer_block_scalars,
            "auto-folding re-wraps prose at 80 columns and re-flows the whole \
             value on a one-word edit"
        );
        assert!(
            o.empty_as_braces,
            "an empty list must render as [], not null"
        );
        assert!(o.compact_list_indent);
        assert!(!o.tagged_enums);
        assert!(o.anchor_generator.is_none());
        assert_eq!(o.indent_step, 2);
        assert!(
            !o.yaml_12,
            "YAML 1.2 stops treating yes/no/on/off as booleans, so they stop \
             being quoted"
        );
        // Left at their defaults, and pinned so the statement is complete.
        assert_eq!(o.min_fold_chars, 32);
        assert_eq!(o.folded_wrap_chars, 80);
        assert_eq!(o.comment_position, CommentPosition::Inline);
    }

    #[test]
    fn writer_quotes_every_string_scalar() {
        let value = hazards();
        let text = emit(&value).unwrap();

        for line in text.lines() {
            let (key, rendered) = line
                .split_once(": ")
                .unwrap_or_else(|| panic!("unexpected line shape: {:?}", line));
            let quoted = rendered.starts_with('\'') || rendered.starts_with('"');
            let block_header = rendered == "|" || rendered.starts_with("|-") || rendered == "|+";
            assert!(
                quoted || block_header,
                "{} rendered bare as {:?} — a YAML reader is free to retype it",
                key,
                rendered
            );
        }

        // The corpus is only worth anything if it survives the round trip.
        let back: Hazards = parse(&text).unwrap();
        assert_eq!(back, value);
    }

    /// A struct shaped like the parts of a feature file that carry prose: one
    /// free-form paragraph, one one-liner, one field that is legitimately
    /// empty, and a list whose elements each make their own choice.
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Prosaic {
        #[serde(serialize_with = "prose")]
        problem: String,
        #[serde(serialize_with = "prose")]
        goal: String,
        #[serde(serialize_with = "prose")]
        agent_handoff: String,
        #[serde(serialize_with = "prose_list")]
        acceptance_criteria: Vec<String>,
    }

    #[test]
    fn prose_uses_block_scalars() {
        let value = Prosaic {
            problem: "The store is one opaque blob.\nA diff shows nothing.".to_string(),
            goal: "Make the ledger reviewable".to_string(),
            agent_handoff: String::new(),
            acceptance_criteria: vec![
                // A line whose trailing space is part of the value.
                "keeps a trailing space \nafter the break".to_string(),
                // An interior line that is nothing but spaces. Stripping these
                // was tried once and corrupts exactly this case.
                "before\n   \nafter".to_string(),
                // A tab is legal block-scalar content.
                "indented\n\twith a tab".to_string(),
                // A carriage return is not, so this one falls back to a
                // double-quoted scalar rather than losing the character.
                "carriage\r\nreturn".to_string(),
            ],
        };

        let text = emit(&value).unwrap();

        assert!(
            text.contains("problem: |-"),
            "multi-line prose must use a literal block:\n{}",
            text
        );
        assert!(
            text.contains("goal: 'Make the ledger reviewable'"),
            "one-line prose must stay a one-line quoted scalar:\n{}",
            text
        );
        assert!(
            text.contains("agent_handoff: ''"),
            "empty prose must be '' and never a block header with no body:\n{}",
            text
        );
        assert!(
            !text.contains('>'),
            "a folded block re-wraps at 80 columns and must never appear:\n{}",
            text
        );
        assert!(
            text.contains("\\r"),
            "a carriage return must fall back to a double-quoted scalar:\n{}",
            text
        );

        // `emit` already verified this, but assert it here too: this test is
        // the one that documents which hazards must survive.
        let back: Prosaic = parse(&text).unwrap();
        assert_eq!(back, value);
    }
}
