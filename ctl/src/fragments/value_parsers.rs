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
