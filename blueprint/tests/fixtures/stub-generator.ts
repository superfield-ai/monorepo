// A stand-in generator for tests/evaluate_baselines.test.ts. It is not a language model: it answers from the
// context it is given, so the test can prove the generator adapter (request shape, typed answer, invalid answers,
// recorded model revision) without a model. Its mode is its first argument. The test runs this source with
// `bun -e` from `/` rather than as a file (see the test's `stub`), so its mode is found by name, not by position.
//
//   grounded  block when a context rule names a retired term before any non-normative marker and is not
//             deprecated; insufficient_context with no context; allow otherwise
//   invalid   answer a decision outside the allowed options
//   drift     report a different model_version on every call
//   allow     answer allow every time, citing every rule in the question
const request = JSON.parse(await Bun.stdin.text());
const mode = process.argv.slice(1).find((a) => ["grounded", "invalid", "drift", "allow"].includes(a)) ?? "grounded";
const allowedKeys = ["allowed_options", "context", "format", "question_rule_ids", "task"];
// The generator must never see the scenario's ID, class, or label.
if (JSON.stringify(Object.keys(request).sort()) !== JSON.stringify(allowedKeys)) {
  process.stdout.write(JSON.stringify({ decision: "leaked", rule_ids: [], model_version: "stub-generator/1" }));
  process.exit(0);
}
const usage = { provider_calls: 0, input_tokens: 0, output_tokens: 0 };
const say = (decision: string, rule_ids: string[], model_version = "stub-generator/1") =>
  process.stdout.write(JSON.stringify({ decision, allowed_options: request.allowed_options, rule_ids, model_version, usage }));

if (mode === "invalid") say("maybe", []);
else if (mode === "drift") say("review", [], `stub-generator/${Math.random()}`);
else if (mode === "allow") say("allow", request.question_rule_ids);
else {
  const context: { kind: string; id: string; deprecated: boolean; text: string }[] = request.context;
  if (context.length === 0) say("insufficient_context", []);
  else {
    const terms = /\b(Leptos|Axum|Tailwind|trunk|sqlx|testcontainers|Playwright|GitHub Actions|rulesets?)\b/i;
    const hit = context.filter((r) => r.kind === "rule" && !r.deprecated && terms.test(r.text.split("Example (non-normative)")[0]));
    say(hit.length > 0 ? "block" : "allow", hit.map((r) => r.id));
  }
}
