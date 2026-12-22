//! A many-item batch step through the real `InferencePromptPort`, the real `melt-inference` client over real HTTP,
//! and the model-service double (`melt_test::model`). No Postgres.
//!
//! Each check is a function that returns `Err` when the behaviour is wrong. The real port must pass it. A
//! deliberately broken port (`Broken`) must fail the matching check, which shows the check detects the defect (the
//! defeat runs). The adopt defeat run uses `without_adopt_for_test()`. A refused key lease has its own broken port,
//! `RecordFirst`, which logs the sending record before the key is loaded. Only a batch step's first attempt with no
//! logged handle, over a log, may say that it sent nothing; every other refused lease keeps the client's own error.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anomaly::conventions::Resource;
use anomaly::model::SpanRow;
use forge_flow::{
    parse_flow_yaml, Driver, DriverError, Ended, LogStore, PortCall, PortReply, PromptPort,
    SendingLog, Start,
};
use forge_flow_model::event_log::{decode_line, Entry, LogRecord};
use forge_flow_model::reduce::{AttemptKey, Command, Event, Verdict};
use forge_flow_model::spend::Spend;
use forge_flow_model::strategy::Strategy;
use forge_flow_model::types::FlowStep;
use melt_flow::prompt_port::{
    attempt_tag, BatchRefused, BuildError, HeldBatches, InferencePromptPort, PendingHandle,
    RequestBuilder, RequestNotSent, StepRequest,
};
// SCOUT(orphan-code-keep-or-delete-decisions) TEST: decision pending: a melt-inference delete forces this test import, and the test, to change.
use melt_inference::{
    ApiKey, BatchRecord, ClientConfig, CredentialError, CredentialSource, InferenceClient,
    InferenceRequest, Rates, ReferenceProvider, RetryPolicy, StaticKey,
};
use melt_test::model::{ModelDouble, Reply};
use serde_json::{json, Value};
use tokio::runtime::Runtime;

const RATES: Rates = Rates {
    input_per_mtok: 3_000_000,
    output_per_mtok: 15_000_000,
    cache_read_per_mtok: 300_000,
    cache_write_per_mtok: 3_750_000,
};

const BATCHES: &str = "/v1/messages/batches";

struct Rig {
    /// Runs the double's server. Kept alive for the test.
    double_rt: Runtime,
    double: ModelDouble,
    /// The port's own runtime, as the worker host has.
    port_rt: Runtime,
}

type Spans = Arc<Mutex<Vec<SpanRow>>>;

impl Rig {
    fn new() -> Rig {
        let double_rt = Runtime::new().unwrap();
        let double = double_rt.block_on(ModelDouble::start());
        Rig {
            double_rt,
            double,
            port_rt: Runtime::new().unwrap(),
        }
    }

    fn client(&self) -> (InferenceClient, Spans) {
        self.client_with(StaticKey(ApiKey::new("sk-test-key")))
    }

    fn client_with(&self, keys: impl CredentialSource + 'static) -> (InferenceClient, Spans) {
        self.client_timed(keys, Duration::from_secs(5))
    }

    fn client_timed(
        &self,
        keys: impl CredentialSource + 'static,
        timeout: Duration,
    ) -> (InferenceClient, Spans) {
        let spans: Spans = Arc::default();
        let mut cfg = ClientConfig::new(
            self.double.url(),
            1_000_000_000,
            RATES,
            Resource::new("melt-flow-test", "0.1.0", "acme", "docs").with_deployment("dep-1"),
        );
        cfg.retry = RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        };
        let sink = Arc::clone(&spans);
        cfg.on_span = Some(Arc::new(move |row| sink.lock().unwrap().push(row)));
        let http = melt_http::Client::builder().timeout(timeout).build();
        let client = InferenceClient::new(http, ReferenceProvider::new(), keys, cfg);
        (client, spans)
    }

    fn posts(&self) -> usize {
        self.double
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path == BATCHES)
            .count()
    }

    fn stop(self) {
        self.double.stop();
        drop(self.port_rt);
        drop(self.double_rt);
    }
}

fn items_of(prompt: &str) -> Vec<(String, InferenceRequest)> {
    prompt
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|id| (id.to_string(), InferenceRequest::new("model-a", id, 64)))
        .collect()
}

/// A step whose id starts with `b` is a batch of one entry under the id `only`. Any other step is a many-item batch whose items are the
/// comma-separated custom ids of its prompt (an empty prompt is an empty item list).
fn builder() -> Box<RequestBuilder> {
    Box::new(|step: &FlowStep, prompt: &str| {
        if step.id.starts_with('b') {
            return Ok(StepRequest::Items(vec![(
                "only".to_string(),
                InferenceRequest::new("model-a", prompt, 64),
            )]));
        }
        Ok(StepRequest::Items(items_of(prompt)))
    })
}

fn key_of(step_id: &str) -> AttemptKey {
    AttemptKey {
        exec_id: "exec-1".to_string(),
        step_id: step_id.to_string(),
        attempt: 1,
    }
}

/// The provider custom id of host id `id` in step `i1`: the attempt tag, an underscore, the id.
fn w(id: &str) -> String {
    format!("{}_{id}", attempt_tag(&key_of("i1")))
}

/// The attempt key text a looking handle of step `i1` carries, as the port builds it.
const KEY_I1: &str = "exec-1/i1/1";

/// Ask with no event log behind the call: the port cannot log a sending record.
fn ask(port: &mut dyn PromptPort, step_id: &str, prompt: &str, handle: Option<&str>) -> PortReply {
    ask_logged(port, step_id, prompt, handle, None)
}

/// The handles a port logged through the sending hook, in order: what the driver would append as `StepPending`.
type Sent = RefCell<Vec<String>>;

/// Ask with a sending hook that keeps every logged handle in `sent`.
fn ask_sent(
    port: &mut dyn PromptPort,
    step_id: &str,
    prompt: &str,
    handle: Option<&str>,
    sent: &Sent,
) -> PortReply {
    let hook = |h: &str| {
        sent.borrow_mut().push(h.to_string());
        Ok(())
    };
    ask_logged(port, step_id, prompt, handle, Some(&hook))
}

fn ask_logged(
    port: &mut dyn PromptPort,
    step_id: &str,
    prompt: &str,
    handle: Option<&str>,
    sending: Option<&SendingLog<'_>>,
) -> PortReply {
    let k = AttemptKey {
        exec_id: "exec-1".to_string(),
        step_id: step_id.to_string(),
        attempt: 1,
    };
    let s = FlowStep {
        id: step_id.to_string(),
        ..FlowStep::default()
    };
    port.prompt(&PortCall {
        key: &k,
        step: &s,
        handle,
        prompt,
        sending,
    })
}

fn pending(reply: PortReply) -> Result<String, String> {
    match reply {
        PortReply::Pending { handle } => Ok(handle),
        other => Err(format!("expected Pending, got {other:?}")),
    }
}

fn finished(reply: PortReply) -> Result<(String, f64, u64), String> {
    match reply {
        PortReply::Finished { reply, spend, .. } => Ok((reply, spend.usd, spend.tokens)),
        other => Err(format!("expected Finished, got {other:?}")),
    }
}

fn record(handle: &str) -> BatchRecord {
    serde_json::from_str(handle).expect("the handle is a batch record")
}

/// A deliberately broken port, for the defeat runs. It adopts like the real one.
#[derive(Clone, Copy)]
enum Defect {
    /// One batch per item instead of one batch.
    PerItem,
    /// The first item's outcome is the step's outcome, as the one-item path does.
    FirstItem,
    /// Spend sums only the items that succeeded.
    SucceededOnlySpend,
    /// Entries carry no usage and no cost.
    NoPerItemUsage,
}

struct Broken<'a> {
    defect: Defect,
    client: &'a InferenceClient,
    runtime: &'a Runtime,
}

impl Broken<'_> {
    fn replay(&self, logged: &str) -> PortReply {
        let handle = self.client.adopt_batch(record(logged)).expect("adopt");
        let status = self
            .runtime
            .block_on(self.client.poll_batch(&handle))
            .expect("poll");
        if !status.ended() {
            return PortReply::Pending {
                handle: logged.to_string(),
            };
        }
        let results = self
            .runtime
            .block_on(self.client.fetch_batch(handle))
            .expect("fetch");
        match self.defect {
            Defect::FirstItem => {
                let first = results.items.into_iter().next().unwrap();
                match first.outcome {
                    Ok(done) => PortReply::Finished {
                        reply: done.text,
                        spend: Spend::default(),
                        node: None,
                    },
                    Err(_) => PortReply::Refused {
                        reason: "first item".into(),
                    },
                }
            }
            _ => {
                let mut micros = 0;
                let mut entries = BTreeMap::new();
                for item in results.items {
                    if item.outcome.is_ok() {
                        micros += item.cost_micros;
                    }
                    entries.insert(item.custom_id, json!({"status": "x"}));
                }
                PortReply::Finished {
                    reply: serde_json::to_string(&entries).unwrap(),
                    spend: Spend {
                        tokens: 0,
                        usd: micros as f64 / 1e6,
                    },
                    node: None,
                }
            }
        }
    }

    fn submit(&self, batches: Vec<Vec<(String, InferenceRequest)>>) -> PortReply {
        let mut last = None;
        for items in batches {
            let h = self
                .runtime
                .block_on(self.client.submit_batch(items))
                .expect("submit");
            last = Some(serde_json::to_string(&h.record()).unwrap());
        }
        PortReply::Pending {
            handle: last.unwrap(),
        }
    }
}

impl PromptPort for Broken<'_> {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        if let Some(logged) = call.handle {
            return self.replay(logged);
        }
        let tag = attempt_tag(call.key);
        let items: Vec<_> = items_of(call.prompt)
            .into_iter()
            .map(|(id, r)| (format!("{tag}_{id}"), r))
            .collect();
        match self.defect {
            Defect::PerItem => self.submit(items.into_iter().map(|i| vec![i]).collect()),
            _ => self.submit(vec![items]),
        }
    }
}

fn message(text: &str, stop: &str, input: u64, output: u64) -> Value {
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "model-a",
        "content": [{"type": "text", "text": text}],
        "stop_reason": stop, "stop_sequence": null,
        "usage": {"input_tokens": input, "output_tokens": output}
    })
}

// ---- checks -------------------------------------------------------------------------------------------------

/// Three items make one batch POST whose body holds all three ids, and a record with three reserved keys.
fn check_single_submit(rig: &Rig, port: &mut dyn PromptPort) -> Result<(), String> {
    let handle = pending(ask(port, "i1", "doc-a,doc_b,doc-c", None))?;
    if rig.posts() != 1 {
        return Err(format!("expected one batch POST, saw {}", rig.posts()));
    }
    let body = rig
        .double
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path == BATCHES)
        .unwrap()
        .json();
    let ids: Vec<&str> = body["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["custom_id"].as_str().unwrap())
        .collect();
    if ids != [w("doc-a"), w("doc_b"), w("doc-c")] {
        return Err(format!("the body holds {ids:?}"));
    }
    let keys: Vec<String> = record(&handle).reserved_micros.keys().cloned().collect();
    if keys != [w("doc-a"), w("doc-c"), w("doc_b")] {
        return Err(format!("reserved keys {keys:?}"));
    }
    Ok(())
}

/// The reply of a four-outcome batch keeps each item apart.
fn check_per_item(reply: PortReply) -> Result<(), String> {
    let (text, _, _) = finished(reply)?;
    let mut v: Value =
        serde_json::from_str(&text).map_err(|e| format!("reply is not JSON: {e}: {text}"))?;
    // Usage and cost have their own check (`check_item_usage`).
    for entry in v
        .as_object_mut()
        .ok_or("reply is not an object")?
        .values_mut()
    {
        let e = entry.as_object_mut().ok_or("entry is not an object")?;
        e.remove("usage");
        e.remove("cost_micros");
    }
    let map = v.as_object().ok_or("reply is not an object")?;
    if map.len() != 4 {
        return Err(format!("{} entries in {text}", map.len()));
    }
    let want = json!({
        "a-ok": {"status": "succeeded", "text": format!("answer {}", w("a-ok")), "stop_reason": "end_turn"},
        "b-refused": {"status": "refused", "text": "I cannot help with that.", "stop_reason": "refused"},
        "c-err": {"status": "errored", "error_type": "overloaded_error"},
        "d-missing": {"status": "missing"},
    });
    if v != want {
        return Err(format!("entries differ: {text}"));
    }
    let order: Vec<&String> = map.keys().collect();
    if order != ["a-ok", "b-refused", "c-err", "d-missing"] {
        return Err(format!("not in custom id order: {order:?}"));
    }
    Ok(())
}

/// Cost micros of an item at RATES: 3 per input token and 15 per output token.
const fn micros(input: u64, output: u64) -> u64 {
    input * 3 + output * 15
}

fn check_spend(reply: PortReply) -> Result<(), String> {
    let (_, usd, tokens) = finished(reply)?;
    // succeeded (10, 5), refused (7, 3), errored (100, 0): every item is paid for.
    let want_usd = (micros(10, 5) + micros(7, 3) + micros(100, 0)) as f64 / 1e6;
    if (usd - want_usd).abs() > 1e-12 {
        return Err(format!("usd {usd} want {want_usd}"));
    }
    // The errored item's usage is not exposed by melt-inference, so its tokens are not summed (decisions.md).
    if tokens != 15 + 10 {
        return Err(format!("tokens {tokens} want 25"));
    }
    Ok(())
}

/// Each entry carries its own usage and settled cost, and the costs sum to Spend.
fn check_item_usage(reply: PortReply) -> Result<(), String> {
    let (text, usd) = match reply {
        PortReply::Finished { reply, spend, .. } => (reply, spend.usd),
        other => return Err(format!("expected Finished, got {other:?}")),
    };
    let v: Value =
        serde_json::from_str(&text).map_err(|e| format!("reply is not JSON: {e}: {text}"))?;
    let usage = |input: u64, output: u64| json!({"input": input, "output": output, "cache_read": 0, "cache_write": 0});
    if v["a-ok"]["usage"] != usage(10, 5) || v["a-ok"]["cost_micros"] != micros(10, 5) {
        return Err(format!("succeeded entry: {}", v["a-ok"]));
    }
    if v["b-refused"]["usage"] != usage(7, 3) || v["b-refused"]["cost_micros"] != micros(7, 3) {
        return Err(format!("refused entry: {}", v["b-refused"]));
    }
    // An errored item has a settled cost and no exposed usage (decisions.md).
    if v["c-err"]["cost_micros"] != micros(100, 0) || v["c-err"].get("usage").is_some() {
        return Err(format!("errored entry: {}", v["c-err"]));
    }
    let sum: u64 = v
        .as_object()
        .ok_or("reply is not an object")?
        .values()
        .map(|e| e["cost_micros"].as_u64().unwrap_or(0))
        .sum();
    if (usd - sum as f64 / 1e6).abs() > 1e-12 {
        return Err(format!("spend {usd} is not the entry sum {sum}"));
    }
    Ok(())
}

/// Results in reverse order, one refusal, one errored item. The fourth, missing item comes from the handle.
fn stage_outcomes(rig: &Rig, errored_usage: bool) {
    rig.double.with(|s| {
        s.results_order = vec![w("c-err"), w("b-refused"), w("a-ok")];
        s.item_results.insert(
            w("b-refused"),
            json!({"type": "succeeded", "message": message("I cannot help with that.", "refusal", 7, 3)}),
        );
        let mut errored = json!({"type": "errored", "error": {"type": "overloaded_error"}});
        if errored_usage {
            errored["usage"] = json!({"input_tokens": 100, "output_tokens": 0});
        }
        s.item_results.insert(w("c-err"), errored);
    });
}

/// The handle of a three-item batch with a fourth reserved key the results never name, so that item is `missing`.
fn with_missing_key(handle: &str) -> String {
    let mut rec = record(handle);
    rec.reserved_micros.insert(w("d-missing"), 1_000);
    serde_json::to_string(&rec).unwrap()
}

/// Submit three items with the real port, then reissue on a fresh client with the real port (`None`) or a broken one.
fn replay_outcomes(defect: Option<Defect>, errored_usage: bool) -> PortReply {
    let rig = Rig::new();
    stage_outcomes(&rig, errored_usage);
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let prompt = "a-ok,b-refused,c-err";
    let first = {
        let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
        pending(ask(&mut port, "i1", prompt, None)).unwrap()
    };
    let handle = with_missing_key(&first);
    let (client2, _) = rig.client();
    let held2 = HeldBatches::default();
    let reply = match defect {
        None => {
            let mut port = InferencePromptPort::new(&client2, &*build, &rig.port_rt, &held2);
            ask(&mut port, "i1", prompt, Some(&handle))
        }
        Some(defect) => {
            let mut broken = Broken {
                defect,
                client: &client2,
                runtime: &rig.port_rt,
            };
            ask(&mut broken, "i1", prompt, Some(&handle))
        }
    };
    rig.stop();
    reply
}

// ---- tests --------------------------------------------------------------------------------------------------

#[test]
fn items_submit_one_batch() {
    let rig = Rig::new();
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    check_single_submit(&rig, &mut port).expect("one batch of three items");
    rig.stop();

    // Defeat run: one batch per item makes three POSTs and the check fails.
    let rig = Rig::new();
    let (client, _) = rig.client();
    let mut broken = Broken {
        defect: Defect::PerItem,
        client: &client,
        runtime: &rig.port_rt,
    };
    let err = check_single_submit(&rig, &mut broken).expect_err("per-item submit is detected");
    assert!(err.contains("expected one batch POST, saw 3"), "{err}");
    rig.stop();
}

#[test]
fn items_replay_adopts_and_submits_nothing() {
    let adopts = |spans: &Spans| {
        spans
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.name == "melt.inference.batch.adopt")
            .count()
    };
    let rig = Rig::new();
    let (client_a, spans_a) = rig.client();
    let (build, held_a) = (builder(), HeldBatches::default());
    let mut port_a = InferencePromptPort::new(&client_a, &*build, &rig.port_rt, &held_a);
    let handle = pending(ask(&mut port_a, "i1", "doc-a,doc-b,doc-c", None)).unwrap();
    assert_eq!(adopts(&spans_a), 0);

    // The double ends the batch at once (polls_before_end is 0). A new client and a new port adopt it.
    let (client_b, spans_b) = rig.client();
    let held_b = HeldBatches::default();
    let mut port_b = InferencePromptPort::new(&client_b, &*build, &rig.port_rt, &held_b);
    let reply = ask(&mut port_b, "i1", "doc-a,doc-b,doc-c", Some(&handle));
    let (text, _, _) = finished(reply).expect("the adopted batch finishes");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v.as_object().unwrap().len(), 3);
    assert_eq!(rig.posts(), 1, "adoption submits nothing");
    assert_eq!(adopts(&spans_b), 1);

    // Defeat run: a port that ignores the handle submits a second batch.
    let (client_c, _) = rig.client();
    let held_c = HeldBatches::default();
    let mut port_c = InferencePromptPort::new(&client_c, &*build, &rig.port_rt, &held_c)
        .without_adopt_for_test();
    let _ = ask(&mut port_c, "i1", "doc-a,doc-b,doc-c", Some(&handle));
    assert_eq!(rig.posts(), 2, "without adopt the same call submits again");
    rig.stop();
}

#[test]
fn items_pending_while_running() {
    let rig = Rig::new();
    rig.double.with(|s| s.polls_before_end = 5);
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    let h1 = pending(ask(&mut port, "i1", "x,y", None)).unwrap();
    let h2 = pending(ask(&mut port, "i1", "x,y", Some(&h1))).unwrap();
    let h3 = pending(ask(&mut port, "i1", "x,y", Some(&h2))).unwrap();
    assert_eq!(h1.as_bytes(), h2.as_bytes());
    assert_eq!(h2.as_bytes(), h3.as_bytes());
    assert_eq!(rig.posts(), 1, "a running batch is never submitted again");
    rig.stop();
}

#[test]
fn items_keep_per_item_outcomes_apart() {
    check_per_item(replay_outcomes(None, false)).expect("each item keeps its own outcome");
    // Defeat run: the first item's outcome as the step's outcome.
    check_per_item(replay_outcomes(Some(Defect::FirstItem), false))
        .expect_err("first-item mapping is detected");
}

#[test]
fn items_spend_sums_every_item() {
    check_spend(replay_outcomes(None, true)).expect("spend sums every item");
    // Defeat run: summing only succeeded items gives a smaller value.
    check_spend(replay_outcomes(Some(Defect::SucceededOnlySpend), true))
        .expect_err("succeeded-only spend is detected");
}

#[test]
fn items_carry_per_item_usage_and_cost() {
    check_item_usage(replay_outcomes(None, true)).expect("each entry has usage and cost");
    // Defeat run: entries with no usage and no cost.
    check_item_usage(replay_outcomes(Some(Defect::NoPerItemUsage), true))
        .expect_err("entries without usage are detected");
}

#[test]
fn items_bad_ids_fail_before_submit() {
    let rig = Rig::new();
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    let long = "x".repeat(48);
    let cases: [(&str, &str); 4] = [
        ("repeat", "a,b,a"),
        ("bad character", "a,b c"),
        ("too long", long.as_str()),
        ("empty list", ""),
    ];
    for (name, prompt) in cases {
        match ask(&mut port, "i1", prompt, None) {
            PortReply::Failed { .. } => {}
            other => panic!("{name}: expected Failed, got {other:?}"),
        }
        assert_eq!(rig.double.count(), 0, "{name}: no provider request");
    }
    // The longest allowed id (64 less the tag and the underscore) and every allowed character still submit.
    let ok = "A".repeat(47);
    pending(ask(&mut port, "i1", &format!("{ok},a-b_9"), None)).expect("good ids submit");
    rig.stop();
}

/// A sending handle for step `i1`, as the port logs it, with the send time `since`.
fn sending_i1(since: u64) -> String {
    PendingHandle::Looking {
        attempt_key: KEY_I1.to_string(),
        since: Some(since),
    }
    .to_handle()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A crash between the submit and the `StepPending` append leaves the sending record as the step's handle. The
/// reissue lists the batches created since its time, finds the one whose custom ids carry the attempt tag, and adopts
/// it without a second submit.
#[test]
fn items_crash_before_pending_append_adopts_by_the_sending_record() {
    let rig = Rig::new();
    let sent = Sent::default();
    let (client_a, _) = rig.client();
    let (build, held_a) = (builder(), HeldBatches::default());
    let mut port_a = InferencePromptPort::new(&client_a, &*build, &rig.port_rt, &held_a);
    let _lost = pending(ask_sent(&mut port_a, "i1", "a,b,c", None, &sent)).unwrap();
    let logged = sent.borrow().clone();
    assert_eq!(logged.len(), 1, "one sending record before the submit");
    // The process dies before the batch handle is logged: the reissue carries the sending record, on a fresh client
    // and host.
    let (client_b, spans_b) = rig.client();
    let held_b = HeldBatches::default();
    let mut port_b = InferencePromptPort::new(&client_b, &*build, &rig.port_rt, &held_b);
    let (text, usd, _) =
        finished(ask(&mut port_b, "i1", "a,b,c", Some(&logged[0]))).expect("adopted and ended");
    let v: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["a", "b", "c"], "the host sees its own ids");
    assert!((usd - 3.0 * micros(10, 5) as f64 / 1e6).abs() < 1e-12);
    assert_eq!(
        rig.posts(),
        1,
        "the unlogged batch is adopted, not submitted again"
    );
    let adopts = spans_b
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.name == "melt.inference.batch.adopt")
        .count();
    assert_eq!(adopts, 1);

    // Defeat run: a port without the adoption lookup submits a second batch.
    let (client_c, _) = rig.client();
    let held_c = HeldBatches::default();
    let mut port_c = InferencePromptPort::new(&client_c, &*build, &rig.port_rt, &held_c)
        .without_adopt_for_test();
    let _ = pending(ask(&mut port_c, "i1", "a,b,c", Some(&logged[0]))).unwrap();
    assert_eq!(
        rig.posts(),
        2,
        "without the lookup the double counts two submissions"
    );
    rig.stop();
}

/// A running candidate cannot be told apart, so the step waits on the same handle. Once it ends the wake adopts it.
#[test]
fn items_lookup_waits_for_a_running_candidate_then_adopts() {
    let rig = Rig::new();
    rig.double.with(|s| s.polls_before_end = 5);
    let sent = Sent::default();
    let (client_a, _) = rig.client();
    let (build, held_a) = (builder(), HeldBatches::default());
    let mut port_a = InferencePromptPort::new(&client_a, &*build, &rig.port_rt, &held_a);
    let _lost = pending(ask_sent(&mut port_a, "i1", "a,b", None, &sent)).unwrap();
    let logged = sent.borrow()[0].clone();

    let (client_b, _) = rig.client();
    let held_b = HeldBatches::default();
    let mut port_b = InferencePromptPort::new(&client_b, &*build, &rig.port_rt, &held_b);
    let waiting = pending(ask_sent(&mut port_b, "i1", "a,b", Some(&logged), &sent))
        .expect("a running candidate waits");
    assert_eq!(
        waiting, logged,
        "the wait keeps the sending record's handle"
    );
    assert_eq!(
        sent.borrow().len(),
        1,
        "a lookup logs no new sending record"
    );
    let again = pending(ask(&mut port_b, "i1", "a,b", Some(&waiting))).unwrap();
    assert_eq!(waiting, again);
    assert_eq!(rig.posts(), 1, "waiting submits nothing");

    rig.double
        .with(|s| s.batches.values_mut().for_each(|b| b.polls_left = 0));
    let reply = ask(&mut port_b, "i1", "a,b", Some(&waiting));
    finished(reply).expect("the ended candidate is adopted");
    assert_eq!(rig.posts(), 1);
    rig.stop();
}

/// Only a batch that carries the attempt tag is adopted. A foreign ended batch in the window is not, so the port
/// submits its own.
#[test]
fn items_lookup_submits_when_no_candidate_carries_the_key() {
    let rig = Rig::new();
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    // A sending record exists (a submit began), and the only batch since is another step's.
    let logged = sending_i1(now_secs());
    let foreign = format!("{}_a", attempt_tag(&key_of("other")));
    rig.port_rt
        .block_on(client.submit_batch(vec![(foreign, InferenceRequest::new("model-a", "a", 64))]))
        .unwrap();
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    pending(ask(&mut port, "i1", "a,b", Some(&logged))).unwrap();
    assert_eq!(
        rig.posts(),
        2,
        "the foreign batch is not adopted: one foreign, one own"
    );
    rig.stop();
}

/// No handle means no sending record, so no submit ever began: the port logs the sending record first, then
/// submits, and lists nothing.
#[test]
fn items_first_issue_logs_a_sending_record_and_submits() {
    let rig = Rig::new();
    let sent = Sent::default();
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    let before = now_secs();
    pending(ask_sent(&mut port, "i1", "a,b", None, &sent)).unwrap();
    let logged = sent.borrow().clone();
    assert_eq!(logged.len(), 1);
    match PendingHandle::parse(&logged[0]) {
        Ok(PendingHandle::Looking {
            attempt_key,
            since: Some(since),
        }) => {
            assert_eq!(attempt_key, KEY_I1);
            assert!(since >= before && since <= now_secs(), "{since}");
        }
        other => panic!("the sending record is a looking handle with a time, got {other:?}"),
    }
    assert_eq!(rig.posts(), 1);
    assert!(
        rig.double
            .requests()
            .iter()
            .all(|r| !(r.method == "GET" && r.path == BATCHES)),
        "a first issue lists nothing"
    );
    rig.stop();
}

/// A sending record that cannot be made durable stops the step before anything is sent.
#[test]
fn a_sending_record_that_fails_to_log_sends_nothing() {
    let rig = Rig::new();
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    let refuse = |_: &str| Err("the log store is down".to_string());
    match ask_logged(&mut port, "i1", "a,b", None, Some(&refuse)) {
        PortReply::Aborted { reason } => {
            assert!(reason.contains("the log store is down"), "{reason}")
        }
        other => panic!("expected Aborted, got {other:?}"),
    }
    assert_eq!(rig.double.count(), 0, "no provider request");
    assert_eq!(
        client.ledger().reserved_micros,
        0,
        "the reservation is released"
    );
    assert!(client.outstanding_reservations().is_empty());
    rig.stop();
}

// ---- the key comes before the sending record ----------------------------------------------------------------

const LEASE_REFUSAL: &str = "the lease was refused: 300 s is over the 60 s maximum";

/// A key source that grants its first `grants` loads and refuses every later one, as a lease service refuses a lease.
#[derive(Clone)]
struct Lease {
    grants: usize,
    loads: Arc<AtomicUsize>,
}

impl Lease {
    fn granting(grants: usize) -> Lease {
        Lease {
            grants,
            loads: Arc::default(),
        }
    }

    fn loads(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }
}

impl CredentialSource for Lease {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        if self.loads.fetch_add(1, Ordering::SeqCst) < self.grants {
            return Ok(ApiKey::new("sk-test-key"));
        }
        Err(CredentialError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            LEASE_REFUSAL,
        )))
    }
}

/// A step that is one call, whatever its id.
fn call_builder() -> Box<RequestBuilder> {
    Box::new(|_, prompt| {
        Ok(StepRequest::Call(InferenceRequest::new(
            "model-a", prompt, 64,
        )))
    })
}

/// One claim under a refused lease. `Err` unless the step aborts with the not-sent error and the flow log holds no
/// `step_pending` record.
fn check_refused_lease(port: &mut dyn PromptPort, log: &mut CrashLog) -> Result<(), String> {
    let flow = parse_flow_yaml(ONE_STEP).expect("the fixture parses");
    let reason = match Driver::new(&flow, port, None, log).run(&start()) {
        Err(DriverError::Aborted { step, reason }) if step == "i1" => reason,
        other => {
            return Err(format!(
                "expected step i1 to abort, got {:?}",
                other.map(|r| r.ended)
            ))
        }
    };
    assert!(
        !log.records.is_empty(),
        "the flow began and issued its step"
    );
    let pending: Vec<&str> = log.records.iter().filter_map(pending_handle).collect();
    if !pending.is_empty() {
        return Err(format!(
            "the flow log holds step_pending records: {pending:?}"
        ));
    }
    if !RequestNotSent::matches(&reason) || !reason.contains(LEASE_REFUSAL) {
        return Err(format!("not the not-sent error: {reason}"));
    }
    Ok(())
}

/// The order this port replaced, for the defeat run: the sending record first, then the submit that loads the key.
struct RecordFirst<'a> {
    client: &'a InferenceClient,
    runtime: &'a Runtime,
}

impl PromptPort for RecordFirst<'_> {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        call.log_sending(&sending_i1(now_secs())).expect("logged");
        let items = items_of(call.prompt);
        match self.runtime.block_on(self.client.submit_batch(items)) {
            Ok(_) => panic!("the lease is refused"),
            Err(e) => PortReply::Aborted {
                reason: e.to_string(),
            },
        }
    }
}

#[test]
fn a_refused_key_lease_ends_the_step_unsent_and_logs_no_sending_record() {
    let rig = Rig::new();
    let build = builder();
    let lease = Lease::granting(0);
    let (client, _) = rig.client_with(lease.clone());
    let held = HeldBatches::default();
    let mut log = CrashLog::default();
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    check_refused_lease(&mut port, &mut log).expect("a refused lease sends and records nothing");
    assert_eq!(lease.loads(), 1, "one key load per submission");
    assert_eq!(rig.double.count(), 0, "no provider request");
    assert_eq!(client.ledger().reserved_micros, 0);
    assert!(client.outstanding_reservations().is_empty());

    // A second refused claim is still the first attempt with no record, so it says the same.
    let (client, _) = rig.client_with(Lease::granting(0));
    let held = HeldBatches::default();
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    check_refused_lease(&mut port, &mut log).expect("still nothing sent");

    // The retried task, with its lease granted, submits once as a first issue: nothing to look for.
    assert!(matches!(
        claim(&rig, &build, &mut log),
        Ok(Ended::Done { outcome: None } | Ended::Waiting { .. })
    ));
    assert_eq!(rig.posts(), 1);
    assert!(
        rig.double
            .requests()
            .iter()
            .all(|r| !(r.method == "GET" && r.path == BATCHES)),
        "a step with no record lists nothing"
    );
    rig.stop();
}

#[test]
fn defeat_run_with_the_record_before_the_key_a_refused_lease_leaves_a_record() {
    let rig = Rig::new();
    let (client, _) = rig.client_with(Lease::granting(0));
    let mut port = RecordFirst {
        client: &client,
        runtime: &rig.port_rt,
    };
    let err = check_refused_lease(&mut port, &mut CrashLog::default())
        .expect_err("the old order is detected");
    assert!(err.contains("holds step_pending records"), "{err}");
    assert_eq!(rig.double.count(), 0, "and yet nothing was ever sent");
    rig.stop();
}

/// The reason is the client's own credential error, with no claim about what was sent.
fn assert_own_error(reason: &str) {
    assert!(reason.starts_with("credential: "), "{reason}");
    assert!(reason.contains(LEASE_REFUSAL), "{reason}");
    assert!(!RequestNotSent::matches(reason), "{reason}");
}

/// A single call logs no record, so no log can prove that it never sent. Even its first issue keeps the client's own
/// error.
#[test]
fn a_refused_key_lease_on_a_single_call_keeps_the_clients_own_error() {
    let rig = Rig::new();
    let build = call_builder();
    let lease = Lease::granting(0);
    let (client, _) = rig.client_with(lease.clone());
    let mut log = CrashLog::default();
    let reason = aborted(claim_on(&rig, &client, &*build, &mut log, &start()));
    assert_own_error(&reason);
    assert!(log.records.iter().all(|r| pending_handle(r).is_none()));
    assert_eq!(lease.loads(), 1);
    assert_eq!(rig.double.count(), 0);
    assert_eq!(client.ledger().reserved_micros, 0);
    rig.stop();
}

/// A single call goes out, times out, and logs nothing. The next issue has no handle and its lease is refused. It
/// must not say that nothing was sent: the provider may bill the first issue.
#[test]
fn a_single_call_that_timed_out_is_never_called_unsent_by_a_later_refused_lease() {
    let rig = Rig::new();
    rig.double
        .with(|s| s.default_call = s.default_call.clone().delayed(Duration::from_secs(2)));
    let build = call_builder();
    let mut log = CrashLog::default();
    let (slow, _) = rig.client_timed(Lease::granting(1), Duration::from_millis(200));
    let first = aborted(claim_on(&rig, &slow, &*build, &mut log, &start()));
    assert!(first.contains("timed out"), "{first}");
    let sent = rig.double.count();
    assert!(sent > 0, "the first issue went out");
    assert!(log.records.iter().all(|r| pending_handle(r).is_none()));

    let (client, _) = rig.client_with(Lease::granting(0));
    let second = aborted(claim_on(&rig, &client, &*build, &mut log, &start()));
    assert_own_error(&second);
    assert_eq!(rig.double.count(), sent, "the refused issue sent nothing");
    rig.stop();
}

/// A retry reissues the step under the next attempt number, with no handle. The earlier attempt sent its batch, so a
/// refused lease on the new attempt must not say that nothing was sent.
#[test]
fn a_new_attempt_after_a_sent_batch_is_never_called_unsent() {
    let rig = Rig::new();
    let build = builder();
    let mut log = CrashLog::default();
    let retry = Start {
        strategies: BTreeMap::from([("i1".to_string(), Strategy::Retry { max_attempts: 2 })]),
        ..start()
    };
    let (good, _) = rig.client();
    let waiting = claim_on(&rig, &good, &*build, &mut log, &retry).expect("submitted");
    assert!(matches!(waiting, Ended::Waiting { .. }), "{waiting:?}");
    // The provider no longer holds the batch: the next poll is answered 404, attempt 1 fails, and the step is retried.
    rig.double.with(|s| s.batches.clear());
    // One grant, for that poll. The new attempt's load is refused.
    let lease = Lease::granting(1);
    let (client, _) = rig.client_with(lease.clone());
    let reason = aborted(claim_on(&rig, &client, &*build, &mut log, &retry));
    assert_own_error(&reason);
    assert_eq!(lease.loads(), 2);
    assert!(
        log.records.iter().any(|r| matches!(
            &r.entry,
            Entry::Command(Command::RunStep { key }) if key.attempt == 2
        )),
        "the refused issue was attempt 2"
    );
    assert_eq!(rig.posts(), 1, "attempt 1 sent one batch");
    rig.stop();
}

/// A caller that keeps no log records no send, so a refused lease never says that nothing was sent.
#[test]
fn a_batch_with_no_log_is_never_called_unsent() {
    let rig = Rig::new();
    let build = builder();
    let (good, _) = rig.client();
    let held = HeldBatches::default();
    let mut port = InferencePromptPort::new(&good, &*build, &rig.port_rt, &held);
    pending(ask(&mut port, "i1", "a,b", None)).expect("sent, with no record kept");

    let (client, _) = rig.client_with(Lease::granting(0));
    let held = HeldBatches::default();
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    assert_own_error(&abort_reason(ask(&mut port, "i1", "a,b", None)));
    assert_eq!(rig.posts(), 1);
    rig.stop();
}

/// The key is loaded before the record is logged, and the send uses that key: one load for the submission.
#[test]
fn the_key_is_loaded_once_and_before_the_sending_record() {
    let rig = Rig::new();
    let lease = Lease::granting(1);
    let (client, _) = rig.client_with(lease.clone());
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    let at_record = RefCell::new(None);
    let hook = |_: &str| {
        *at_record.borrow_mut() = Some((lease.loads(), rig.double.count()));
        Ok(())
    };
    pending(ask_logged(&mut port, "i1", "a,b", None, Some(&hook))).expect("submitted");
    assert_eq!(
        *at_record.borrow(),
        Some((1, 0)),
        "at the record: one load, nothing sent"
    );
    assert_eq!(lease.loads(), 1, "the send loads no second key");
    assert_eq!(rig.posts(), 1);
    rig.stop();
}

fn abort_reason(reply: PortReply) -> String {
    match reply {
        PortReply::Aborted { reason } => reason,
        other => panic!("expected Aborted, got {other:?}"),
    }
}

/// A reissue with a logged handle may follow a send, so a refused lease there is never the not-sent error.
#[test]
fn a_reissue_with_a_logged_handle_never_claims_nothing_was_sent() {
    let rig = Rig::new();
    let (build, calls) = (builder(), call_builder());
    // A batch the first claim submitted, for the resume case.
    let (good, _) = rig.client();
    let held = HeldBatches::default();
    let mut port = InferencePromptPort::new(&good, &*build, &rig.port_rt, &held);
    let batch = pending(ask(&mut port, "i1", "a,b", None)).unwrap();
    // A sending record whose time is past every batch, so the lookup finds no candidate and goes on to submit.
    let looking = sending_i1(now_secs() + 3_600);

    let cases: [(&str, &RequestBuilder, &str, usize); 4] = [
        ("a lookup that cannot list", &*build, &looking, 0),
        ("a lookup that cannot submit", &*build, &looking, 1),
        ("a resumed batch", &*build, &batch, 0),
        ("a step the builder now makes a call", &*calls, &looking, 0),
    ];
    for (name, build, handle, grants) in cases {
        let lease = Lease::granting(grants);
        let (client, _) = rig.client_with(lease.clone());
        let held = HeldBatches::default();
        let mut port = InferencePromptPort::new(&client, build, &rig.port_rt, &held);
        let reason = abort_reason(ask(&mut port, "i1", "a,b", Some(handle)));
        assert!(reason.contains(LEASE_REFUSAL), "{name}: {reason}");
        assert!(!RequestNotSent::matches(&reason), "{name}: {reason}");
        assert_eq!(lease.loads(), grants + 1, "{name}");
    }
    assert_eq!(rig.posts(), 1, "only the first claim's batch was submitted");
    rig.stop();
}

// ---- the driver over the real port: the crash between the sending record and StepPending ----------------------

const ONE_STEP: &str = "name: one\nsteps:\n  - id: i1\n    prompt: a,b,c\n";

/// An event log shared by every driver built over it, as the product's Postgres is. `crash_at_batch` refuses the
/// append of a batch handle's `StepPending`, which is the host dying after the submit and before that append.
/// `crash_after_sending` stores a sending record and then fails the append, which is the host dying after the record
/// and before the send. `skip_sending` acknowledges a sending record and keeps nothing (the defeat run).
#[derive(Default)]
struct CrashLog {
    records: Vec<LogRecord>,
    crash_at_batch: bool,
    crash_after_sending: bool,
    skip_sending: bool,
}

fn pending_handle(record: &LogRecord) -> Option<&str> {
    match &record.entry {
        Entry::Event(Event::StepPending { handle, .. }) => Some(handle),
        _ => None,
    }
}

impl LogStore for CrashLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        Ok(self.records.clone())
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        for record in records {
            if let Some(handle) = pending_handle(record) {
                let looking = matches!(
                    PendingHandle::parse(handle),
                    Ok(PendingHandle::Looking { .. })
                );
                if looking && self.skip_sending {
                    continue;
                }
                if !looking && self.crash_at_batch {
                    return Err("the host died before the batch handle was logged".into());
                }
            }
            let mut record = record.clone();
            record.seq = self.records.len() as u64;
            let sending = pending_handle(&record).is_some_and(|handle| {
                matches!(
                    PendingHandle::parse(handle),
                    Ok(PendingHandle::Looking { .. })
                )
            });
            self.records.push(record);
            if sending && self.crash_after_sending {
                return Err("the host died after the sending record".into());
            }
        }
        Ok(())
    }
}

fn start() -> Start {
    Start {
        exec_id: "exec-1".to_string(),
        ..Start::default()
    }
}

/// One claim: a new client, a new port and a new driver over `log`.
fn claim(rig: &Rig, build: &RequestBuilder, log: &mut CrashLog) -> Result<Ended, DriverError> {
    let (client, _) = rig.client();
    claim_on(rig, &client, build, log, &start())
}

/// One claim with a chosen client and start: a new port and a new driver over `log`.
fn claim_on(
    rig: &Rig,
    client: &InferenceClient,
    build: &RequestBuilder,
    log: &mut CrashLog,
    start: &Start,
) -> Result<Ended, DriverError> {
    let flow = parse_flow_yaml(ONE_STEP).expect("the fixture parses");
    let held = HeldBatches::default();
    let mut port = InferencePromptPort::new(client, build, &rig.port_rt, &held);
    Driver::new(&flow, &mut port, None, log)
        .run(start)
        .map(|r| r.ended)
}

/// The reason a claim ended with when step `i1` aborted.
fn aborted(claimed: Result<Ended, DriverError>) -> String {
    match claimed {
        Err(DriverError::Aborted { step, reason }) if step == "i1" => reason,
        other => panic!("expected step i1 to abort, got {other:?}"),
    }
}

/// The host dies after the sending record and before the batch's `StepPending`. The next claim replays the log,
/// adopts the batch, and the flow finishes. Returns the number of batch submits the model double saw.
fn crash_then_claim(skip_sending: bool) -> usize {
    let rig = Rig::new();
    let build = builder();
    let mut log = CrashLog {
        crash_at_batch: true,
        skip_sending,
        ..CrashLog::default()
    };
    match claim(&rig, &build, &mut log) {
        Err(DriverError::Log(why)) => assert!(why.contains("host died"), "{why}"),
        other => panic!("the first claim dies at the append, got {other:?}"),
    }
    assert_eq!(rig.posts(), 1, "the first claim submitted once");
    log.crash_at_batch = false;
    let ended = claim(&rig, &build, &mut log).expect("the next claim runs");
    if !skip_sending {
        assert_eq!(
            ended,
            Ended::Done { outcome: None },
            "the adopted batch ends the flow"
        );
    }
    let posts = rig.posts();
    rig.stop();
    posts
}

#[test]
fn a_crash_between_the_sending_record_and_step_pending_submits_once() {
    assert_eq!(
        crash_then_claim(false),
        1,
        "the next claim adopts the batch"
    );
}

/// Defeat run: with the sending record skipped, the next claim has no handle and submits a second batch.
#[test]
fn defeat_run_without_the_sending_record_the_crash_submits_twice() {
    assert_eq!(crash_then_claim(true), 2);
}

/// The host dies after the sending record and before the send. The next claim holds the record, so it lists the
/// provider's batches, finds none, and submits once.
#[test]
fn a_crash_between_the_sending_record_and_the_send_lists_then_submits_once() {
    let rig = Rig::new();
    let build = builder();
    let mut log = CrashLog {
        crash_after_sending: true,
        ..CrashLog::default()
    };
    match claim(&rig, &build, &mut log) {
        Err(DriverError::Log(why)) => assert!(why.contains("host died"), "{why}"),
        other => panic!("the first claim dies at the append, got {other:?}"),
    }
    assert_eq!(rig.double.count(), 0, "nothing was sent");
    assert_eq!(log.records.iter().filter_map(pending_handle).count(), 1);
    log.crash_after_sending = false;
    let waiting = claim(&rig, &build, &mut log).expect("the next claim runs");
    assert!(matches!(waiting, Ended::Waiting { .. }), "{waiting:?}");
    let first = rig.double.requests().remove(0);
    assert_eq!(
        (first.method.as_str(), first.path.as_str()),
        ("GET", BATCHES),
        "it looks before it sends"
    );
    assert_eq!(rig.posts(), 1);
    assert_eq!(
        claim(&rig, &build, &mut log).expect("the batch ends"),
        Ended::Done { outcome: None }
    );
    assert_eq!(rig.posts(), 1);
    rig.stop();
}

/// A log written before the sending record existed replays. Its looking handle has no time, so the port lists the
/// provider's whole history once, finds the batch by its tag, and adopts it.
#[test]
fn a_log_from_before_the_sending_record_replays_and_adopts() {
    let rig = Rig::new();
    let build = builder();
    let tag = attempt_tag(&key_of("i1"));
    let (client, _) = rig.client();
    let wire: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|id| {
            (
                format!("{tag}_{id}"),
                InferenceRequest::new("model-a", *id, 64),
            )
        })
        .collect();
    rig.port_rt.block_on(client.submit_batch(wire)).unwrap();
    let lines = [
        r#"{"event":"started","exec_id":"exec-1","budget":null,"strategies":{},"now":1700000000,"seq":0}"#,
        r#"{"command":"run_step","key":{"exec_id":"exec-1","step_id":"i1","attempt":1},"seq":1}"#,
        r#"{"event":"step_pending","key":{"exec_id":"exec-1","step_id":"i1","attempt":1},"handle":"{\"looking_for\":\"exec-1/i1/1\"}","seq":2}"#,
    ];
    let mut log = CrashLog {
        records: lines
            .iter()
            .map(|l| decode_line(l).expect("an old line decodes"))
            .collect(),
        ..CrashLog::default()
    };
    let ended = claim(&rig, &build, &mut log).expect("the old log replays");
    assert_eq!(ended, Ended::Done { outcome: None });
    assert_eq!(rig.posts(), 1, "the batch is adopted, not submitted again");
    rig.stop();
}

/// A builder that panics when called: the port must not call it.
fn panicking_builder() -> Box<RequestBuilder> {
    Box::new(
        |step: &FlowStep, _prompt: &str| -> Result<StepRequest, BuildError> {
            panic!(
                "the builder was called for step {} on a wake that resumes a logged batch",
                step.id
            )
        },
    )
}

/// A wake that resumes a logged batch handle never calls the builder: in the same process (the port holds the
/// handle), and on a new client that adopts the batch. A one-entry batch replies as Items too.
#[test]
fn a_resumed_batch_never_calls_the_builder() {
    let rig = Rig::new();
    rig.double.with(|s| s.polls_before_end = 5);
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let never = panicking_builder();
    let items = {
        let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
        pending(ask(&mut port, "i1", "a,b", None)).unwrap()
    };
    let one = {
        let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
        pending(ask(&mut port, "b1", "hello", None)).unwrap()
    };

    // Same process: the batch is still running, so the wake answers Pending with the same handle.
    let mut port = InferencePromptPort::new(&client, &*never, &rig.port_rt, &held);
    let again = pending(ask(&mut port, "i1", "a,b", Some(&items))).expect("still running");
    assert_eq!(again, items);
    rig.double
        .with(|s| s.batches.values_mut().for_each(|b| b.polls_left = 0));

    // A new client adopts each ended batch, and the reply keeps its shape with nothing built.
    let (client2, _) = rig.client();
    let held2 = HeldBatches::default();
    let mut port = InferencePromptPort::new(&client2, &*never, &rig.port_rt, &held2);
    let (text, _, _) = finished(ask(&mut port, "i1", "a,b", Some(&items))).expect("items end");
    let v: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["a", "b"], "the many-item reply");
    let (text, _, _) = finished(ask(&mut port, "b1", "hello", Some(&one))).expect("one entry ends");
    let v: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["only"], "a one-entry batch replies as Items");
    assert_eq!(rig.posts(), 2, "a resume submits nothing");
    rig.stop();
}

/// A builder error ends the step with the reply its variant maps to, before any provider request.
#[test]
fn a_build_error_maps_to_its_reply_by_variant() {
    let rig = Rig::new();
    let (client, _) = rig.client();
    let held = HeldBatches::default();
    let changed: Box<RequestBuilder> = Box::new(|_: &FlowStep, _: &str| {
        Err(BuildError::SourceChanged(
            "doc-7 is now revision 3".to_string(),
        ))
    });
    let mut port = InferencePromptPort::new(&client, &*changed, &rig.port_rt, &held);
    match ask(&mut port, "i1", "a,b", None) {
        PortReply::Refused { reason } => {
            assert!(reason.contains("doc-7 is now revision 3"), "{reason}")
        }
        other => panic!("a source identity change is Refused, got {other:?}"),
    }
    let other: Box<RequestBuilder> =
        Box::new(|_: &FlowStep, _: &str| Err(BuildError::from("no template".to_string())));
    let mut port = InferencePromptPort::new(&client, &*other, &rig.port_rt, &held);
    match ask(&mut port, "i1", "a,b", None) {
        PortReply::Failed { reason } => assert_eq!(reason, "no template"),
        other => panic!("another build failure is Failed, got {other:?}"),
    }
    assert_eq!(rig.double.count(), 0, "no provider request");
    rig.stop();
}

// ---- stop reasons, refused submissions and provider messages -----------------------------------------------

/// Stands for anything a provider's error message can echo.
const MARKER: &str = "PLANTED-PROVIDER-MESSAGE-7f3a";

/// The provider's error body, as it answers a refused request and an errored item.
fn provider_error() -> Value {
    json!({"type": "error", "error": {"type": "invalid_request_error", "message": MARKER}})
}

/// Each entry of a finished reply names its item's stop reason, and names none when the provider gave none.
fn check_stop_reasons(reply: &str) -> Result<(), String> {
    let v: Value = serde_json::from_str(reply).map_err(|e| e.to_string())?;
    let want = [
        ("end", Some("end_turn")),
        ("max", Some("max_tokens")),
        ("no", Some("refused")),
        ("other", Some("pause_turn")),
        ("none", None),
    ];
    for (id, word) in want {
        if v[id].is_null() || v[id].get("stop_reason").and_then(Value::as_str) != word {
            return Err(format!("{id} should stop with {word:?}: {}", v[id]));
        }
    }
    Ok(())
}

#[test]
fn items_name_each_stop_reason() {
    let rig = Rig::new();
    rig.double.with(|s| {
        for (id, stop) in [
            ("end", json!("end_turn")),
            ("max", json!("max_tokens")),
            ("no", json!("refusal")),
            ("other", json!("pause_turn")),
            ("none", Value::Null),
        ] {
            let mut answer = message("text", "", 1, 1);
            answer["stop_reason"] = stop;
            s.item_results
                .insert(w(id), json!({"type": "succeeded", "message": answer}));
        }
    });
    let (client, _) = rig.client();
    let (build, held) = (builder(), HeldBatches::default());
    let mut port = InferencePromptPort::new(&client, &*build, &rig.port_rt, &held);
    let prompt = "end,max,no,other,none";
    let handle = pending(ask(&mut port, "i1", prompt, None)).unwrap();
    let (reply, _, _) = finished(ask(&mut port, "i1", prompt, Some(&handle))).expect("ended");
    check_stop_reasons(&reply).expect("each entry names its stop reason");

    // Defeat run: the same reply with no stop reason, as the port wrote it before, is detected.
    let mut bare: Value = serde_json::from_str(&reply).unwrap();
    for entry in bare.as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("stop_reason");
    }
    check_stop_reasons(&bare.to_string()).expect_err("a reply with no stop reason is detected");
    rig.stop();
}

/// The marker is in no text of a run: no reply, no logged event, no span.
fn check_no_marker(seen: &[String]) -> Result<(), String> {
    match seen.iter().find(|text| text.contains(MARKER)) {
        Some(text) => Err(format!("the provider's message leaked: {text}")),
        None => Ok(()),
    }
}

/// The reply of the one finished step on the log.
fn step_reply(log: &CrashLog) -> String {
    log.records
        .iter()
        .find_map(|r| match &r.entry {
            Entry::Event(Event::StepFinished { reply, .. }) => Some(reply.clone()),
            _ => None,
        })
        .expect("a step finished")
}

/// Everything a run shows: the step's reply, the flow's end, every logged event and every span.
fn shown(log: &CrashLog, ended: &Ended, spans: &Spans) -> Vec<String> {
    let mut seen = vec![step_reply(log), format!("{ended:?}")];
    seen.extend(log.records.iter().map(|r| format!("{:?}", r.entry)));
    seen.extend(spans.lock().unwrap().iter().map(|s| format!("{s:?}")));
    seen
}

/// A refused submission reads as the step id, the kind and the status.
fn check_refused(reason: &str) -> Result<(), String> {
    let got = BatchRefused::parse(reason).ok_or_else(|| format!("not batch_refused: {reason}"))?;
    if (got.step.as_str(), got.kind.as_str(), got.status) != ("i1", "inference.rejected", Some(400))
    {
        return Err(format!("read as {got:?}"));
    }
    Ok(())
}

#[test]
fn a_refused_submission_is_a_typed_failure_with_no_provider_message() {
    let rig = Rig::new();
    rig.double
        .push_batch_create(Reply::json(400, provider_error()));
    let (client, spans) = rig.client();
    let mut log = CrashLog::default();
    let ended = claim_on(&rig, &client, &*builder(), &mut log, &start()).expect("the flow ends");
    assert!(
        log.records.iter().any(|r| matches!(
            &r.entry,
            Entry::Event(Event::StepFinished {
                verdict: Verdict::Failed,
                ..
            })
        )),
        "the step is Failed"
    );
    check_refused(&step_reply(&log)).expect("the app can read the refusal");
    check_no_marker(&shown(&log, &ended, &spans)).expect("no provider message");
    assert_eq!(rig.posts(), 1);

    // Defeat runs: the client's free text is not the typed error, and a reason that carries the message is detected.
    check_refused("request rejected with 400").expect_err("free text is detected");
    check_no_marker(&[provider_error().to_string()]).expect_err("a leaked message is detected");
    rig.stop();
}

/// A batch the builder's own check refuses is the same typed error, with no HTTP status.
#[test]
fn a_batch_that_fails_the_request_check_is_refused_with_no_status() {
    let rig = Rig::new();
    let (client, _) = rig.client();
    let held = HeldBatches::default();
    let empty_model: Box<RequestBuilder> = Box::new(|_: &FlowStep, _: &str| {
        Ok(StepRequest::Items(vec![(
            "a".to_string(),
            InferenceRequest::new("", "text", 64),
        )]))
    });
    let mut port = InferencePromptPort::new(&client, &*empty_model, &rig.port_rt, &held);
    let PortReply::Failed { reason } = ask(&mut port, "i1", "a", None) else {
        panic!("expected Failed");
    };
    let got = BatchRefused::parse(&reason).expect("typed");
    assert_eq!(
        (got.kind.as_str(), got.status),
        ("inference.invalid_request", None),
        "{reason}"
    );
    assert_eq!(rig.double.count(), 0, "nothing was sent");
    rig.stop();
}

#[test]
fn an_errored_item_keeps_its_type_and_no_provider_message() {
    let rig = Rig::new();
    rig.double.with(|s| {
        s.item_results.insert(
            w("b"),
            json!({"type": "errored", "error": provider_error()}),
        );
    });
    let (client, spans) = rig.client();
    let mut log = CrashLog::default();
    let build = builder();
    claim_on(&rig, &client, &*build, &mut log, &start()).expect("submitted");
    let ended = claim_on(&rig, &client, &*build, &mut log, &start()).expect("the batch ends");
    let v: Value = serde_json::from_str(&step_reply(&log)).unwrap();
    assert_eq!(v["b"]["status"], "errored");
    assert_eq!(v["b"]["error_type"], "invalid_request_error");
    check_no_marker(&shown(&log, &ended, &spans)).expect("no provider message");
    rig.stop();
}
