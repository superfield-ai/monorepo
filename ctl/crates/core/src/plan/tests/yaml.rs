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
