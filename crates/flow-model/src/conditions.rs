//! The one condition evaluator.
//!
//! `forge-flow` used to carry a second, near-identical copy of this file, and
//! that duplication is exactly what let the precedence bug documented on
//! [`evaluate_condition`] live: a fix or a test on either copy said nothing
//! about the other, and the copy the production path actually calls (this one,
//! via `forge_core::evaluate_condition_on` from `Database::flow_advance`) was
//! the one nobody was testing. `crates/flow/src/conditions.rs` and
//! `forge-core` re-export this module.

use serde_json::Value;

use crate::types::StepOutcome;

/// The comparison operators, each carrying whether it negates the match, and
/// each spelled with the spaces around it. Requiring the spaces is what lets an
/// expected value contain the same characters — `.status == a=b` compares
/// against the literal `a=b` — and what keeps ` != ` from also reading as ` = `.
const COMPARISONS: [(&str, bool); 3] = [(" == ", false), (" != ", true), (" = ", false)];

/// A parsed condition.
///
/// Parsing is a separate step from evaluating because otherwise "this is not a
/// condition at all" has nowhere to go but a verdict, and whichever verdict it
/// picks is a lie. That is not hypothetical: while this was one recursive
/// `-> bool` function, a bare path returned `false` ("matches nothing") and a
/// bare path under a `!` therefore returned **`true`** — an unconditional
/// branch, which is the same class of silent mis-route this module exists to
/// close. With a parse step, `! .ok` is a refusal rather than a value.
#[derive(Debug)]
enum Cond<'a> {
    /// `a || b || …`
    Any(Vec<Cond<'a>>),
    /// `a && b && …`
    All(Vec<Cond<'a>>),
    /// `!a`
    Not(Box<Cond<'a>>),
    /// `.path == expected`, or `!=` with `negated` set.
    Compare {
        path: &'a str,
        expected: &'a str,
        negated: bool,
    },
    /// `success()`, `failure()`, `always()` — a test on the upstream step's
    /// conclusion rather than on any field of its value.
    Func(OutcomeFunc),
}

/// The three condition functions, which read the outcome's *conclusion*.
///
/// Deliberately a closed set spelled with their parentheses rather than an
/// open call syntax: the grammar has no arguments, no nesting and no user
/// functions, and every one of those would be a new way for a branch to mean
/// something the flow author did not write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeFunc {
    Success,
    Failure,
    Always,
}

/// Evaluate one branch condition against the JSON a flow step returned.
///
/// The grammar is the one `docs/architecture.md` advertises: `.path == value`,
/// `.path != value`, `!cond`, `a && b`, `a || b`, and parentheses. Precedence
/// is the ordinary one — `||` binds loosest, then `&&`, then a leading `!`,
/// and a comparison binds tightest.
///
/// A condition that does not parse **matches nothing**, so a malformed branch
/// falls through to the step's `default:` instead of firing. It cannot be
/// reported from here — routing has one bit to answer with — which is why
/// [`check_condition`] exists and why `parse_flow_yaml` calls it: the loud
/// refusal happens when a flow is registered, and this is only the backstop for
/// a flow that got past it (registered before the check existed, or built as
/// `FlowStep`s and handed straight to `Database::register_flow`).
///
/// **The order of the checks in [`parse`] is the whole point of this module.**
/// It used to test `" == "` first and reach the `&&`/`||` splitter only when no
/// comparison was found, so the documented example
/// `.novel == true && .existing_feature == null` parsed as a *single* equality
/// whose expected value was the literal string
/// `true && .existing_feature == null`. That is equal to nothing, so every
/// compound condition in every flow silently fell through to `default:` — not
/// an edge case, the advertised way to write a branch. Splitting before
/// comparing is what makes the operators mean what the docs say. Anything
/// added there later has to preserve that order.
///
/// The cost of the fix, stated so nobody rediscovers it as a regression: an
/// expected *value* can no longer contain `&&`, `||` or a leading `!`, because
/// those are now operators wherever they appear outside parentheses. Comparing
/// against the literal string `Tom && Jerry` was only ever possible by accident
/// of the bug.
///
/// A leading `!` binds *looser* than the comparison to its right:
/// `!.ok == true` means `!(.ok == true)`, not C's `(!.ok) == true`. The C
/// reading is not expressible in this grammar — the left side of `==` is a path
/// into the response, never a boolean expression — so the reading that negates
/// the whole comparison is the only one that means anything. This shape was
/// broken for the identical reason as the compound one: `" == "` was found and
/// consumed the condition before the `!` was ever stripped, leaving
/// `!.ok` as the path.
pub fn evaluate_condition(condition: &str, response: &Value) -> bool {
    evaluate_condition_on_outcome(condition, &StepOutcome::success(response.clone()))
}

/// The same evaluation, against a whole [`StepOutcome`] rather than a bare
/// reply — which is what `success()`, `failure()` and `always()` need, since a
/// conclusion is not a field of the value.
///
/// [`evaluate_condition`] is this function with the conclusion assumed to be
/// `Success`, and that assumption is the honest one for its callers: a bare
/// `Value` reaches this module only from a prompt step whose reply parsed,
/// which is a step that succeeded. It means `always()` is true and `failure()`
/// is false there, rather than either of them being unanswerable.
pub fn evaluate_condition_on_outcome(condition: &str, outcome: &StepOutcome) -> bool {
    match parse(condition) {
        Ok(parsed) => eval(&parsed, outcome),
        Err(_) => false,
    }
}

/// Whether `condition` is a condition at all, with the reason when it is not.
///
/// Called by `forge_flow::parse_flow_yaml`, so a flow file naming a branch this
/// evaluator cannot read is refused at `flow register` time rather than routing
/// to the wrong step for the rest of its life. `Database::register_flow` takes
/// already-built `FlowStep`s and does not go through the YAML parser, so this
/// is a gate on the file surface, not an invariant of the stored flow — see
/// [`evaluate_condition`] for what happens to the ones that slip past.
pub fn check_condition(condition: &str) -> Result<(), String> {
    parse(condition).map(|_| ())
}

/// Build the [`Cond`] tree, loosest operator first, so that precedence falls
/// out of the recursion order rather than out of a table.
fn parse(condition: &str) -> Result<Cond<'_>, String> {
    let cond = condition.trim();

    // Before anything else, because every step below is written for an
    // expression whose parentheses close. An unbalanced one does not fail
    // those steps, it slips past them: `strip_wrapping_parens` declines,
    // `split_top_level` finds no operator at depth zero because the depth
    // never returns to zero, and what reaches the comparison is `(.a == 1`,
    // whose *path* is `(.a`. No response has a key called `(.a`, so the
    // comparison is false — and under a leading `!` that false became
    // `true` for every response the flow would ever see. A branch that is
    // unconditionally taken is the exact failure this module exists to stop,
    // so the malformed input is refused here rather than allowed to decay
    // into a lookup miss.
    if !parens_balance(cond) {
        return Err(unbalanced_parens(cond));
    }

    if let Some(inner) = strip_wrapping_parens(cond) {
        return parse(inner);
    }

    if let Some(parts) = split_top_level(cond, "||") {
        return Ok(Cond::Any(
            parts.into_iter().map(parse).collect::<Result<_, _>>()?,
        ));
    }

    if let Some(parts) = split_top_level(cond, "&&") {
        return Ok(Cond::All(
            parts.into_iter().map(parse).collect::<Result<_, _>>()?,
        ));
    }

    if let Some(rest) = cond.strip_prefix('!') {
        return Ok(Cond::Not(Box::new(parse(rest)?)));
    }

    // Before the comparison search, because these are whole terms with no
    // operator in them: a function reaching the comparison arm would be read
    // as a bare path and refused.
    match cond {
        "success()" => return Ok(Cond::Func(OutcomeFunc::Success)),
        "failure()" => return Ok(Cond::Func(OutcomeFunc::Failure)),
        "always()" => return Ok(Cond::Func(OutcomeFunc::Always)),
        _ => {}
    }

    // Leftmost operator wins, so an expected value that happens to contain
    // another operator cannot steal the parse from the real one:
    // `.msg == a != b` compares `.msg` against `a != b`, and does not read
    // `.msg == a` as a path.
    let comparison = COMPARISONS
        .iter()
        .filter_map(|&(op, negated)| cond.find(op).map(|idx| (idx, op, negated)))
        .min_by_key(|(idx, _, _)| *idx);

    match comparison {
        Some((idx, op, negated)) => {
            let path = cond[..idx].trim();
            // A balanced expression can still hand a parenthesis to the path:
            // `(.a == 1) == 2` closes every bracket it opens, yet the leftmost
            // operator splits it into the path `(.a` and the expected value
            // `1) == 2`. That is the same always-false lookup the balance
            // check above was added to prevent, arriving by a different route,
            // so the path is checked on its own rather than trusted because
            // the whole string balanced. The expected value is deliberately
            // *not* checked: it is bare unquoted text, and `.msg == (hello)`
            // is a legitimate thing to compare against.
            if path.contains('(') || path.contains(')') {
                return Err(not_a_path(path));
            }
            Ok(Cond::Compare {
                path,
                expected: cond[idx + op.len()..].trim(),
                negated,
            })
        }
        // A bare path is not a truth test in this grammar. There is no
        // `.field` meaning "field is present and truthy", and inventing one
        // would mean deciding what `0`, `""` and `[]` are worth — a guess this
        // language has no business making about somebody else's JSON. So a
        // bare path is not a condition, and neither is `!` applied to one:
        // rejecting it here is what keeps `! .ok` from evaluating to `true`
        // whatever `.ok` holds, which is how the old `-> bool` shape composed.
        None => Err(not_a_condition(cond)),
    }
}

/// Whether every `(` in `cond` is closed, and none closes before it opens.
///
/// Deliberately a whole-string question asked once at the top of [`parse`],
/// rather than a check inside [`strip_wrapping_parens`]: that function answers
/// "are these parentheses wrapping the whole expression", and returning `None`
/// is its honest answer for `(.a == 1) && (.b == 2)` as much as for `(.a == 1`.
/// Only one of those two is malformed, and telling them apart is not its job.
fn parens_balance(cond: &str) -> bool {
    let mut depth = 0i32;
    for ch in cond.chars() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

/// Why the left side of a comparison cannot be read as a path.
fn not_a_path(path: &str) -> String {
    format!(
        "`{}` is not a path: a parenthesis reached the left of a comparison, \
         which means the grouping does not say what it looks like it says. \
         Write `(.a == 1) && (.b == 2)` rather than `(.a == 1) == 2`.",
        path
    )
}

/// Why `cond`'s parentheses do not close, phrased for whoever wrote the flow.
fn unbalanced_parens(cond: &str) -> String {
    format!(
        "`{}` has unbalanced parentheses. Every `(` must be closed — an \
         unclosed one used to be read as part of a field name, which made the \
         comparison false and, under a leading `!`, made the branch always \
         taken.",
        cond
    )
}

/// Why `cond` is not a condition, phrased for whoever wrote the flow file.
fn not_a_condition(cond: &str) -> String {
    if cond.is_empty() {
        "empty condition: expected a comparison such as `.field == value`".to_string()
    } else {
        format!(
            "`{}` is not a condition: every operand must be a comparison such as \
             `.field == value`. A bare path is not a truth test here — write \
             `.field == true` rather than `.field`, and `!(.field == true)` or \
             `.field != true` rather than `! .field`.",
            cond
        )
    }
}

/// Answer a parsed condition. All the ordering work happened in [`parse`];
/// this is the boring half on purpose.
fn eval(cond: &Cond<'_>, outcome: &StepOutcome) -> bool {
    match cond {
        Cond::Any(parts) => parts.iter().any(|p| eval(p, outcome)),
        Cond::All(parts) => parts.iter().all(|p| eval(p, outcome)),
        Cond::Not(inner) => !eval(inner, outcome),
        Cond::Compare {
            path,
            expected,
            negated,
        } => matches_simple(get_path(&outcome.value, path), expected) != *negated,
        Cond::Func(OutcomeFunc::Success) => outcome.conclusion.is_success(),
        Cond::Func(OutcomeFunc::Failure) => outcome.conclusion.is_failure(),
        Cond::Func(OutcomeFunc::Always) => true,
    }
}

/// Split `cond` on every occurrence of `sep` that is not inside parentheses,
/// or `None` when `sep` does not occur at the top level at all.
///
/// Byte offsets throughout, taken from `char_indices` rather than from a
/// running count of scalars. The previous version collected `chars()` into a
/// `Vec` and then used the *scalar* index to slice the original `&str`, which
/// is a byte offset — so any condition containing a non-ASCII character before
/// an operator sliced mid-codepoint and panicked. A branch condition comparing
/// against a name, a title or anything else a human wrote is the ordinary case
/// for that, not an exotic one.
fn split_top_level<'a>(cond: &'a str, sep: &str) -> Option<Vec<&'a str>> {
    let mut depth = 0usize;
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut resume = 0usize;

    for (i, ch) in cond.char_indices() {
        if i < resume {
            continue;
        }
        match ch {
            '(' => depth += 1,
            // Saturating rather than signed: an unbalanced `)` is malformed
            // input, and letting the depth go negative would make every
            // operator after it invisible instead of merely mis-grouped.
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && cond[i..].starts_with(sep) => {
                parts.push(cond[start..i].trim());
                start = i + sep.len();
                resume = start;
            }
            _ => {}
        }
    }

    if parts.is_empty() {
        return None;
    }
    parts.push(cond[start..].trim());
    Some(parts)
}

/// The inside of `cond` when the whole expression is wrapped in one pair of
/// parentheses, otherwise `None`.
///
/// The balance check is what stops `(.a == 1) && (.b == 2)` — which starts with
/// `(` and ends with `)` without being wrapped in either — from being stripped
/// to `.a == 1) && (.b == 2`.
fn strip_wrapping_parens(cond: &str) -> Option<&str> {
    let inner = cond.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0i32;
    for ch in inner.chars() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    if depth == 0 {
        Some(inner.trim())
    } else {
        None
    }
}

/// Read a dotted path such as `.data.status` out of the step response.
///
/// `true` and `false` are refused as paths so that a response carrying a field
/// literally named `true` cannot be reached by writing the bare word, which
/// would make `true == true` depend on the response's shape.
fn get_path<'a>(response: &'a Value, path: &str) -> Option<&'a Value> {
    if path == "true" || path == "false" {
        return None;
    }
    let key = path.trim_start_matches('.').trim_start_matches('/');

    let mut current = response;
    for part in key.split('.') {
        match current {
            Value::Object(map) => {
                current = map.get(part)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Compare one JSON value against the bare, unquoted text on the right of an
/// operator.
///
/// A *missing* field compares equal to `null`, which is not a convenience:
/// `docs/architecture.md`'s own example branches on
/// `.existing_feature == null` against a classifier that is free to omit the
/// key entirely rather than send an explicit null.
fn matches_simple(val: Option<&Value>, expected: &str) -> bool {
    match (val, expected) {
        (Some(Value::Bool(b)), "true") => *b,
        (Some(Value::Bool(b)), "false") => !*b,
        (Some(Value::String(s)), other) => s == other,
        (Some(Value::Number(n)), other) => {
            n.as_i64()
                .map(|ni| ni.to_string() == other)
                .unwrap_or(false)
                || n.as_u64()
                    .map(|nu| nu.to_string() == other)
                    .unwrap_or(false)
                || n.as_f64()
                    .map(|nf| nf.to_string() == other)
                    .unwrap_or(false)
        }
        (Some(Value::Null), "null") => true,
        (None, "null") => true,
        (Some(v), _) if v.is_null() => expected == "null",
        _ => false,
    }
}

/// The truth table every caller of [`evaluate_condition`] is entitled to.
///
/// Kept as data rather than as one `#[test]` per row so that the same rows can
/// be replayed where routing actually happens: `db.rs`'s persisted
/// `Database::flow_advance` path, which reaches this function through
/// `dag::evaluate_condition_on` and falls through to the step's `default:`.
/// That replay is the one that matters — testing the predicate alone is what
/// let the precedence bug live, since the copy `flow_advance` called was the
/// untested one. `forge-flow` replays the table too, but through a `pub use`
/// and a six-line `for` loop over it, so treat those two as one check that the
/// deleted copy is really gone, not as independent evidence.
///
/// Each row is `(condition, response JSON, expected verdict)`.
///
/// Compiled **unconditionally** rather than behind `#[cfg(test)]` for the same
/// reason as `plan::git`'s spawn counter: one of the replays lives in another
/// crate, and forge-core is built without `cfg(test)` for that crate's test
/// binary, so a test-only table would simply not exist where it is needed.
pub const CONDITION_TRUTH_TABLE: &[(&str, &str, bool)] = &[
    // Unbalanced parentheses. Each of these used to be `true` for every
    // response, because the unclosed `(` became part of the path, the lookup
    // missed, and the leading `!` inverted the miss. They are pinned against
    // responses that would satisfy the condition the author plainly meant, so
    // a regression that resurrects the old reading shows up as `true` here.
    ("!(.a == 1", r#"{"a": 1}"#, false),
    ("!(.a == 1", r#"{"a": 9}"#, false),
    ("!(.a == 1", r#"{}"#, false),
    ("! (.a == 1", r#"{"a": 1}"#, false),
    ("!(.ok == true && .b == 2", r#"{"ok": true, "b": 2}"#, false),
    ("!(.a == 1 || .b == 2", r#"{"a": 1}"#, false),
    (".a == 1)", r#"{"a": 1}"#, false),
    // Balanced, and still not readable: the leftmost operator hands `(.a` to
    // the path, so the grouping does not mean what it looks like it means.
    ("(.a == 1) == 2", r#"{"a": 1}"#, false),
    ("!((.a == 1) == 2)", r#"{"a": 1}"#, false),
    // Equality, the shapes `matches_simple` distinguishes.
    (".ok == true", r#"{"ok": true}"#, true),
    (".ok == true", r#"{"ok": false}"#, false),
    (".ok == false", r#"{"ok": false}"#, true),
    (".status == done", r#"{"status": "done"}"#, true),
    (".status == done", r#"{"status": "pending"}"#, false),
    (".count == 3", r#"{"count": 3}"#, true),
    (".count == 3", r#"{"count": 4}"#, false),
    (".ratio == 0.5", r#"{"ratio": 0.5}"#, true),
    (".ok = true", r#"{"ok": true}"#, true),
    (
        ".data.status == ready",
        r#"{"data": {"status": "ready"}}"#,
        true,
    ),
    // Missing and null fields.
    (".missing == null", r#"{}"#, true),
    (".x == null", r#"{"x": null}"#, true),
    (".x == null", r#"{"x": "present"}"#, false),
    (".missing != null", r#"{}"#, false),
    // Inequality.
    (".status != done", r#"{"status": "pending"}"#, true),
    (".status != done", r#"{"status": "done"}"#, false),
    // `docs/architecture.md`'s own documented example, which is the case that
    // used to parse as a single equality against the literal string
    // `true && .existing_feature == null`.
    (
        ".novel == true && .existing_feature == null",
        r#"{"novel": true, "existing_feature": null}"#,
        true,
    ),
    (
        ".novel == true && .existing_feature == null",
        r#"{"novel": true}"#,
        true,
    ),
    (
        ".novel == true && .existing_feature == null",
        r#"{"novel": true, "existing_feature": "auth"}"#,
        false,
    ),
    (
        ".novel == true && .existing_feature == null",
        r#"{"novel": false, "existing_feature": null}"#,
        false,
    ),
    // `&&` and `||`, including three operands and the precedence between them:
    // `||` binds loosest, so this is `(.a && .b) || .c`, true on `.c` alone.
    (
        ".a == 1 && .b == 2 && .c == 3",
        r#"{"a":1,"b":2,"c":3}"#,
        true,
    ),
    (
        ".a == 1 && .b == 2 && .c == 3",
        r#"{"a":1,"b":2,"c":9}"#,
        false,
    ),
    (".a == 1 || .b == 2", r#"{"a":9,"b":2}"#, true),
    (".a == 1 || .b == 2", r#"{"a":9,"b":9}"#, false),
    (
        ".a == 1 && .b == 2 || .c == 3",
        r#"{"a":9,"b":9,"c":3}"#,
        true,
    ),
    (
        ".a == 1 && .b == 2 || .c == 3",
        r#"{"a":1,"b":9,"c":9}"#,
        false,
    ),
    // Parentheses override that: `.a && (.b || .c)` is false when `.a` is.
    (
        ".a == 1 && (.b == 2 || .c == 3)",
        r#"{"a":9,"b":9,"c":3}"#,
        false,
    ),
    (
        ".a == 1 && (.b == 2 || .c == 3)",
        r#"{"a":1,"b":9,"c":3}"#,
        true,
    ),
    ("(.a == 1)", r#"{"a":1}"#, true),
    ("((.a == 1) && (.b == 2))", r#"{"a":1,"b":2}"#, true),
    // Negation on its own — a whole condition that is nothing but a `!` and
    // its operand — with and without the space, over a comparison and over a
    // parenthesised group.
    ("!.ok == true", r#"{"ok": false}"#, true),
    ("!.ok == true", r#"{"ok": true}"#, false),
    ("! .ok == true", r#"{"ok": false}"#, true),
    ("! .ok == true", r#"{"ok": true}"#, false),
    ("!(.a == 1 && .b == 2)", r#"{"a":1,"b":9}"#, true),
    ("!(.a == 1 && .b == 2)", r#"{"a":1,"b":2}"#, false),
    // …and combined with a comparison beside it, where the `!` must bind
    // tighter than the `&&` and looser than the `==`.
    ("!.a == 1 && .b == 2", r#"{"a":9,"b":2}"#, true),
    ("!.a == 1 && .b == 2", r#"{"a":1,"b":2}"#, false),
    // A bare path is not a predicate, so `!` applied to one is not a
    // condition either. These rows exist because the answer used to be
    // `true` — for both spellings, and for a lone `!` — which is an
    // unconditional branch, the loudest possible version of the mis-route
    // this table is here to prevent. `flow register` refuses all four now;
    // a flow that got past it must still match nothing.
    (".ok", r#"{"ok": true}"#, false),
    ("!.ok", r#"{"ok": true}"#, false),
    ("!.ok", r#"{"ok": false}"#, false),
    ("! .ok", r#"{"ok": true}"#, false),
    ("! .ok", r#"{"ok": false}"#, false),
    ("!", r#"{}"#, false),
    ("!(.ok)", r#"{"ok": true}"#, false),
    // Non-ASCII on both sides of the operator, and around it: the splitter
    // used to slice these mid-codepoint and panic.
    (".naïve == café", r#"{"naïve": "café"}"#, true),
    (".naïve == café", r#"{"naïve": "thé"}"#, false),
    (
        ".name == 日本 && .emoji == 🚀",
        r#"{"name": "日本", "emoji": "🚀"}"#,
        true,
    ),
    (".name == 日本 || .emoji == 🚀", r#"{"name": "x"}"#, false),
    ("!.name == café", r#"{"name": "thé"}"#, true),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_truth_table_holds_when_called_directly() {
        for (cond, response, expected) in CONDITION_TRUTH_TABLE {
            let value: Value = serde_json::from_str(response).unwrap();
            assert_eq!(
                evaluate_condition(cond, &value),
                *expected,
                "condition {:?} against {}",
                cond,
                response
            );
        }
    }

    /// The bug in its original form, spelled out rather than left as one row of
    /// the table: before the precedence fix this returned `false` for a
    /// response the branch was written to match, because the expected value was
    /// the literal string `true && .existing_feature == null`.
    #[test]
    fn the_documented_compound_example_takes_the_branch_it_advertises() {
        let cond = ".novel == true && .existing_feature == null";
        assert!(evaluate_condition(
            cond,
            &json!({"novel": true, "existing_feature": null})
        ));
        assert!(!evaluate_condition(
            cond,
            &json!({"novel": true, "existing_feature": "auth"})
        ));
    }

    /// The same bug wearing a different hat: `" == "` was found before the `!`
    /// prefix was stripped, so the path was `!.ok` — which is no field — and
    /// the condition was false whatever `.ok` held.
    #[test]
    fn a_leading_bang_negates_the_comparison_after_it() {
        assert!(evaluate_condition("!.ok == true", &json!({"ok": false})));
        assert!(!evaluate_condition("!.ok == true", &json!({"ok": true})));
        assert!(evaluate_condition(
            "!.status == done",
            &json!({"status": "pending"})
        ));
    }

    #[test]
    fn or_binds_looser_than_and() {
        let cond = ".a == 1 && .b == 2 || .c == 3";
        assert!(
            evaluate_condition(cond, &json!({"a": 9, "b": 9, "c": 3})),
            "must group as (.a && .b) || .c"
        );
        assert!(!evaluate_condition(cond, &json!({"a": 1, "b": 9, "c": 9})));
    }

    /// Parentheses have to survive as grouping rather than reaching `get_path`
    /// as part of a key: `(.a == 1)` once looked up a field called `(` .
    #[test]
    fn parentheses_group_and_do_not_leak_into_the_path() {
        assert!(evaluate_condition("(.a == 1)", &json!({"a": 1})));
        assert!(evaluate_condition(
            "(.a == 1) && (.b == 2)",
            &json!({"a": 1, "b": 2})
        ));
        assert!(!evaluate_condition(
            "(.a == 1) && (.b == 2)",
            &json!({"a": 1, "b": 9})
        ));
    }

    /// A parenthesis that does not close makes the whole condition
    /// unreadable, and unreadable matches nothing.
    ///
    /// This test used to assert the opposite of its last line: that
    /// `.a == 1) || .b == 2` still routed on its `||`, on the reasoning that
    /// a stray `)` "must not hide the operator after it". That reasoning
    /// guessed at what the author meant, and guessing is what made the
    /// sibling case dangerous — `!(.a == 1` guessed too, decided the path was
    /// `(.a`, found nothing there, and handed `!` a `false` to invert, so the
    /// branch was taken for every response the flow would ever see. There is
    /// no reading of a malformed condition that is safe to act on, so all of
    /// these refuse, and [`check_condition`] refuses them at registration
    /// where a human is still watching.
    #[test]
    fn unbalanced_parentheses_match_nothing_rather_than_being_guessed_at() {
        for cond in [
            "(.a == 1",
            ".a == 1) && .b == 2",
            ".a == 1) || .b == 2",
            "!(.a == 1",
            "! (.a == 1",
        ] {
            assert!(
                !evaluate_condition(cond, &json!({"a": 1, "b": 2})),
                "`{cond}` matched a response that satisfies the condition it \
                 looks like it means, which is how an unreadable branch gets \
                 taken"
            );
            assert!(
                check_condition(cond).is_err(),
                "`{cond}` was accepted at registration"
            );
        }
    }

    /// Balanced, and still not readable: the leftmost operator hands `(.a` to
    /// the path, so the grouping does not mean what it looks like it means.
    /// The balance check cannot catch this one — every bracket closes.
    #[test]
    fn a_parenthesis_that_reaches_the_path_is_refused_though_it_balances() {
        assert!(!evaluate_condition("(.a == 1) == 2", &json!({"a": 1})));
        assert!(check_condition("(.a == 1) == 2").is_err());
        // The grouping the author almost certainly meant still parses.
        assert!(evaluate_condition(
            "(.a == 1) && (.b == 2)",
            &json!({"a": 1, "b": 2})
        ));
    }

    /// Multi-byte characters anywhere in the condition — before the operator,
    /// after it, and around a `&&` — used to slice a `&str` at a scalar index
    /// and panic. Asserting the verdict rather than merely "did not panic"
    /// keeps this honest.
    #[test]
    fn non_ascii_conditions_do_not_panic_and_still_compare() {
        assert!(evaluate_condition(
            ".naïve == café",
            &json!({"naïve": "café"})
        ));
        assert!(evaluate_condition(
            ".name == 日本 && .emoji == 🚀",
            &json!({"name": "日本", "emoji": "🚀"})
        ));
        assert!(!evaluate_condition("é || .b == 1", &json!({"b": 9})));
        assert!(!evaluate_condition("🚀", &json!({})));
    }

    /// The right-hand side is bare text, so an operator inside it must not
    /// out-rank the real one to its left.
    #[test]
    fn the_leftmost_comparison_operator_wins() {
        assert!(evaluate_condition(
            ".msg == a != b",
            &json!({"msg": "a != b"})
        ));
        assert!(evaluate_condition(
            ".msg == a = b",
            &json!({"msg": "a = b"})
        ));
    }

    #[test]
    fn a_condition_with_no_operator_matches_nothing() {
        assert!(!evaluate_condition(".ok", &json!({"ok": true})));
        assert!(!evaluate_condition("", &json!({"ok": true})));
    }

    /// The regression this grammar's shape is chosen to make impossible.
    /// While the evaluator was one recursive `-> bool`, a bare path answered
    /// `false` and `!` inverted it, so `! .ok` — the spelling
    /// `docs/architecture.md` used to advertise for negation — was an
    /// unconditional `true`: the branch fired on every response, whatever the
    /// field held, and on a response that did not have the field at all.
    #[test]
    fn negating_a_bare_path_is_not_a_free_true() {
        for cond in ["! .ok", "!.ok", "!", "!(.ok)", "! !.ok"] {
            assert!(
                !evaluate_condition(cond, &json!({"ok": true})),
                "{cond:?} must not match"
            );
            assert!(
                !evaluate_condition(cond, &json!({"ok": false})),
                "{cond:?} must not match"
            );
            assert!(
                !evaluate_condition(cond, &json!({})),
                "{cond:?} must not match"
            );
        }
    }

    /// Matching nothing is the backstop, not the answer: a flow file is
    /// supposed to be told. The message has to name the fragment that failed,
    /// since the operand of a `!` deep inside a compound condition is not
    /// something you find by re-reading the whole line.
    #[test]
    fn check_condition_refuses_what_evaluate_condition_can_only_shrug_at() {
        assert!(check_condition(".ok == true").is_ok());
        assert!(check_condition("!(.a == 1) && (.b == 2 || .c == 3)").is_ok());

        let err = check_condition("! .ok").unwrap_err();
        assert!(err.contains("`.ok`"), "{err}");
        assert!(err.contains(".field == true"), "{err}");

        assert!(check_condition("").unwrap_err().contains("empty"));
        assert!(check_condition(".novel == true || .ok").is_err());
        assert!(check_condition(".a == 1 && (.b == 2 || .c)").is_err());
    }

    /// A malformed operand poisons the whole condition rather than being
    /// quietly treated as `false`, so `.a == 1 || .ok` does not half-work on
    /// the strength of its good half. Half-working is what would let a
    /// mistyped branch sit in a flow for months looking correct.
    #[test]
    fn one_unreadable_operand_makes_the_whole_condition_unreadable() {
        assert!(!evaluate_condition(".a == 1 || .ok", &json!({"a": 1})));
        assert!(!evaluate_condition(".a == 1 && .ok", &json!({"a": 1})));
        assert!(evaluate_condition(
            ".a == 1 || .ok == true",
            &json!({"a": 1})
        ));
    }

    /// The three functions parse as whole terms, so a flow using them is
    /// accepted at register time rather than silently skipping every guarded
    /// step for the rest of its life.
    #[test]
    fn the_condition_functions_are_conditions() {
        for f in ["success()", "failure()", "always()"] {
            assert!(check_condition(f).is_ok(), "{} should parse", f);
        }
        // Not an open call syntax: anything else with parentheses is still
        // refused rather than guessed at.
        assert!(check_condition("cancelled()").is_err());
        assert!(check_condition("success(1)").is_err());
    }

    /// They compose with the rest of the grammar, which is the point of
    /// parsing them as terms rather than special-casing whole conditions.
    #[test]
    fn the_functions_compose_with_comparisons_and_operators() {
        use crate::types::{StepConclusion, StepOutcome};
        let failed = StepOutcome {
            value: serde_json::json!({"retryable": true}),
            conclusion: StepConclusion::Failure,
        };
        assert!(evaluate_condition_on_outcome(
            "failure() && .retryable == true",
            &failed
        ));
        assert!(!evaluate_condition_on_outcome(
            "success() && .retryable == true",
            &failed
        ));
        assert!(evaluate_condition_on_outcome("!success()", &failed));
        assert!(evaluate_condition_on_outcome(
            "success() || failure()",
            &failed
        ));
    }

    /// A bare `Value` reaches the evaluator from a prompt step whose reply
    /// parsed — a step that succeeded — so the legacy surface answers the
    /// functions consistently rather than unanswerably.
    #[test]
    fn a_bare_value_evaluates_as_a_successful_outcome() {
        let v = serde_json::json!({"ok": true});
        assert!(evaluate_condition("success()", &v));
        assert!(evaluate_condition("always()", &v));
        assert!(!evaluate_condition("failure()", &v));
    }
}
