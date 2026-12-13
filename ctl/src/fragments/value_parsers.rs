// clap value parsers for `Commands`' arguments. Included by `src/lib.rs`, which stays under the navigation
// ceiling in tests/source_layout.rs.

/// The clap parser for a `FeatureKind` argument.
///
/// clap cannot see the valid kinds through `FromStr`, so `--kind bug` used to
/// be rejected without ever naming `feature`, `dev-scout` or `chore` — neither
/// in the error nor in `--help`. Handing clap the possible values makes it
/// print them in both places, and taking them from `FeatureKind::ALL` means
/// the advertised list is the parsed list rather than a copy of it that a new
/// kind could leave behind.
fn kind_value_parser() -> impl clap::builder::TypedValueParser<Value = FeatureKind> {
    // Imported here rather than at the top of the file: `map` is the only
    // thing this needs from the trait, and nothing else in the module wants it.
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(FeatureKind::ALL.map(|kind| kind.as_str())).map(|s| {
        // Infallible by construction: clap only hands back one of the strings
        // it was given, and those come from the same array `from_str` searches.
        s.parse::<FeatureKind>()
            .expect("clap yields only the possible values, all of which parse")
    })
}

fn ordering_value_parser() -> impl clap::builder::TypedValueParser<Value = ChecklistOrdering> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(
        ChecklistOrdering::ALL.map(|ordering| ordering.as_str()),
    )
    .map(|s| {
        s.parse::<ChecklistOrdering>()
            .expect("clap yields only the possible values, all of which parse")
    })
}

/// `force-close --reason`: refused at argument parsing when empty or blank,
/// so a close that says nothing about why never reaches the plan.
fn reason_value_parser(text: &str) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("the reason must not be empty or blank".to_string());
    }
    Ok(trimmed.to_string())
}

/// A problem statement as it should be stored, or the reason it must not be.
///
/// Every route by which a problem statement reaches a feature goes through
/// here, because the rule is a property of the store rather than of one
/// command: a blank problem is worse than a false one, since nothing
/// downstream can tell an emptied statement apart from work nobody has
/// specified yet. Leaving that rule to `set-problem` alone would let
/// `add-feature ""` create the state `set-problem` refuses to create, and
/// `capture -m ""` blank one that already reads true.
///
/// The text is trimmed on the way in as well as tested, so a statement pasted
/// out of an editor is not stored wrapped in the whitespace that came with it.
pub fn clean_problem(text: &str) -> Result<String, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Problem must not be empty");
    }
    Ok(trimmed.to_string())
}
