# melt-inference

`melt-inference` is a provider-neutral client for model APIs. A Melt app uses it to send single calls and batches, to keep spend under a cap, and to check that quoted evidence is really in the source. It is built on `melt-http`, which supplies request ids, trace propagation, bearer tokens and deadlines. The vendor decision is in `docs/decisions.md`, 2026-11-04.

`melt-inference` is database-free. It links `melt-http` with default features off, so its tree has no `melt-auth`, `melt-data`, `melt-pg` or Postgres client, with any feature it offers. A database-free worker can link it. Cargo unifies features, so a default-features link here would pull `melt-auth` into every worker that links `melt-inference`, and that worker could not undo it. The client builds each request's `Ctx` with `melt_http::Ctx::new`, which compiles with `auth` on or off. `scripts/check-melt-inference-deps.sh` fails if a database crate returns.

## Shape

```text
InferenceClient
  melt_http::Client      the only transport
  Provider               a codec: request -> bytes, bytes -> decoded response
  CredentialSource       where the key comes from
  Ledger                 the in-process spend ledger (reserve, settle, release)
  ClientConfig           base URL, cap, rates, retry policy, span and log sinks, optional parent trace
```

Modules, each under `crates/melt-inference/src/`:

- `request.rs`: `InferenceRequest` with one `mode` field (`Text`, `Structured(schema)`, `Citations`), and `RequestSpec`, the flat form that can name both citations and a schema and is checked at run time.
- `document.rs`: `Document` blocks whose source is plain text or base64 bytes with a media type, the provider's `DocumentLimits`, and the check that holds a request to them.
- `provider.rs`: the `Provider` trait, `Capabilities`, `WireRequest`, and the Message Batches methods written once as trait defaults over each item's single-call body.
- `reference.rs`: the reference adapter. It writes the Messages-shaped JSON the local test double serves. The tests pin its exact bytes.
- `bought.rs`: the rig-core adapter, behind the optional `bought-adapter` feature. It is the only module that names rig-core.
- `client.rs`: the call path, retries, batches, `structured_grounded`, `adopt_batch`.
- `cap.rs` and `accounting.rs`: the ledger and integer micro-unit pricing.
- `grounding.rs`: `check_quotes`. `citations.rs`: the `Citation` type.
- `credential.rs`: `ApiKey`, `CredentialSource`, and the interim `SealedFileSource`.
- `span.rs`: one span row per operation and one ERROR log row per failure.
- `stop.rs`: `StopReason`, the typed reason a model stopped, including a refusal.

## The call path

Every call and every batch submission takes the same steps in this order:

1. Check the request. An empty model or a zero output limit is invalid. A mode the provider does not declare returns `UnsupportedMode`. A `RequestSpec` that asks for citations and a structured output together returns `CitationsWithStructuredOutput`. A base64 document is held to the provider's limits (see Documents).
2. Encode it with the provider.
3. Reserve the estimate in the ledger, in one critical section. A refusal returns `CapRefused` and sends nothing.
4. Load the key from the credential source. A failure releases the reservation.
5. Send through `melt-http` with the retry budget. The span's trace context is passed to `melt-http`, so the HTTP request is a child of the inference span.
6. Decode the 2xx body with the provider.
7. Settle at the reported usage and release the rest. A send or decode failure releases the reservation unspent.
8. Emit one span row, and one ERROR log row when the operation failed.

Nothing before step 4 touches the key, and nothing before step 5 touches the network.

A batch submission can be taken in two parts. `prepare_batch(items)` runs steps 1 to 4 and returns a `PreparedBatch`, which holds the reservation and the key. `PreparedBatch::send` runs the rest with that key, so the submission still loads it once. `submit_batch` is the two calls in a row. A caller that keeps its own record of a send writes it between the two, and then a submission that can never be sent (a bad item, a refused cap, a refused key) leaves no record. A dropped `PreparedBatch` sends nothing, releases its reservation and emits no span. A failed preparation emits the submit span. `tests/batch.rs` holds this. `melt-flow` uses it (`flow.md`, "A request that was never sent").

## Providers

A provider is a codec. It never sends anything. `encode_call` returns a path, headers without the key, and body bytes. `decode_call` reads a 2xx body. `auth` says where the client puts the key: `Bearer`, through `melt-http`'s bearer layer, or a named header marked sensitive. A bought crate therefore cannot bring its own HTTP client, TLS stack or retry policy.

Batches follow the Message Batches shape: `POST {root}` with `{"requests":[{"custom_id","params"}]}`, `GET {root}/{id}` until `processing_status` is `ended`, `GET {root}/{id}/results` as JSON lines, and `POST {root}/{id}/cancel`. The default trait methods write and read this shape around each item's single-call body, so an adapter that encodes single calls gets batches from them. No library that passes the transport filter covers batches, so Melt writes this part under every option.

The conformance suite (`tests/conformance.rs`) is generic over `Provider`. It runs for the reference adapter always, and for the rig-core adapter when the `bought-adapter` feature is on. It checks meaning (path, key header, typed parts, decoded output, refusals, a batch round trip), not exact bytes, because a bought codec's key order changes with its releases. Exact bytes are pinned for the reference adapter in `tests/request_shape.rs` and `tests/citations.rs`.

## Documents

A `Document` has an optional title and a source. The source is `Text`, the document's own UTF-8 text, `Base64` with a media type and standard base64 data, or `ContainerUpload`, a Files API file id (see Images and container uploads below). The base64 media types are `application/pdf` and `image/png`. In JSON a text document is `{"title"?, "text"}` and a PDF is `{"title"?, "media_type": "application/pdf", "data"}`. A document with both forms, or neither, does not deserialize. On the Messages wire a PDF is `{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":..}}`. The reference adapter writes it, and the rig-core adapter passes it to rig as `DocumentSourceKind::Base64` with `DocumentMediaType::PDF`.

A provider declares base64 documents by giving its limits in `Capabilities::base64_documents`. A provider that gives none refuses a base64 document with `UnsupportedDocument`, which names the provider and the media type. Before anything is reserved or sent, the client decodes every base64 document, counts its PDF pages, and checks the request against the limits:

- Size. Every byte the request carries (prompt, system, titles, text documents and the base64 data) against `max_request_bytes`. Over it returns `DocumentTooLarge` with the byte count and the limit.
- Pages. The page objects of every PDF in the request against `max_pages`. Over it returns `DocumentTooManyPages` with the count and the limit.
- Data that is not standard base64 returns `InvalidRequest`.

Both adapters default to `MESSAGES_DOCUMENT_LIMITS`, the Messages API's published PDF limits: 128 MB per request on the first-party API, and 600 pages per request, 100 when the request's context window is under 1M tokens. Both limits cover the whole request. Melt takes 128,000,000 bytes and 100 pages, the page limit that holds for every model. Source: [PDF support, "Check PDF requirements"](https://platform.claude.com/docs/en/build-with-claude/pdf-support), read 4 November 2026. A page is a `/Type /Page` object. A PDF that keeps its page objects in compressed object streams counts low, and the provider's own check then refuses it with `Rejected`.

The limits are set per adapter at construction, and `capabilities()` reports the configured ones. `ReferenceProvider::new()` and `RigProvider::anthropic(model)` take the default. `.with_document_limits(DocumentLimits { max_request_bytes, max_pages })` sets others. A rig-core adapter is built for one model, so its limits are that model's: a model whose requests run with a 1M-token context window can take `max_pages: 600`. Melt does not know which models have that window. The app that builds the adapter sets it.

### Images and container uploads

A PNG is `Document::png(bytes)`: a `Base64` source with media type `image/png`. Both adapters write it as `{"type":"image","source":{"type":"base64","media_type":"image/png","data":..}}`, before the prompt and in document order. An image block has no title, so a title on it is not sent. The rig-core adapter passes it to rig as image content. Its base64 bytes count against `max_request_bytes` and it has no pages. In JSON it is `{"media_type": "image/png", "data"}`.

A DOCX or XLSX is uploaded unchanged with `InferenceClient::upload_file(name, media_type, bytes)`. It sends `POST /v1/files` (`Provider::files_root`) as `multipart/form-data` with one part named `file`, carrying the file name, the media type and the bytes. The body is written in melt-inference, with a random boundary checked absent from the bytes, so no crate is added. It returns `UploadedFile { id, size_bytes }`. It loads the key, retries as every call does, and emits one `melt.inference.file.upload` span. The bytes are never logged. A file over `FILES_API_MAX_BYTES` (500,000,000 bytes, the Files API's published limit) is refused with `FileTooLarge` before anything is loaded or sent. Upload is free, so nothing is reserved. `InferenceClient::delete_file(id)` sends `DELETE /v1/files/{id}` and succeeds on any 2xx. A 404 is `FileNotFound`, so a caller cleaning up after a restart can treat it as done. Files persist until deleted. Cleanup is the caller's. An upload retried after a timeout or a 5xx can leave a second file at the provider, which the caller cleans up too.

A caller passes the upload with `Document::container_upload(&uploaded)`. Both adapters write it as `{"type":"container_upload","file_id":..}` in document order. A request holding one or more carries `tools: [{"type":"code_execution_20260521","name":"code_execution"}]`, once, so Claude opens the original file in its code execution container. A request with none carries no `tools` field, so its body is byte-identical to before. The estimate counts a container upload's `size_bytes` at one token per three bytes, which over-reserves for an office file. In JSON it is `{"file_id", "size_bytes"}`. A batch item carries the same blocks and tool in its `params`, because a batch item is its single-call body. A code execution reply interleaves `server_tool_use` and `*_code_execution_tool_result` blocks with `text`. Both adapters decode it to its text blocks alone.

A provider declares these inputs in `Capabilities::images` and `Capabilities::files`. A request with an image or a container upload to a provider that declares neither is refused by name with `UnsupportedDocument` (media type `image/png` or `container_upload`) before anything is reserved or sent. `upload_file` is refused the same way when `files` is false. An image is a base64 document too, so it also needs `base64_documents`. Both shipped adapters declare all three. File calls carry `Provider::file_headers`. The rig-core adapter sends its `anthropic-version` there, as on batches. `RigProvider::with_version("2026-10-21")` pins that header on its calls, batches and file calls. Without it the header stays rig-core's default, so no existing request changes. rig-core 0.46 has no `container_upload` block, so the adapter splices each one into the body rig encoded, and passes the tool through rig's `additional_params.tools` (`melt/docs/decisions.md`, 2026-11-21).

Out of scope: JPEG, GIF and WebP images, an image or PDF by `file_id` source, reading files Claude writes in the container, the Files API download and list calls, and reusing a container across requests.

`InferenceClient::check(&request)` is public. It is the exact check `call` and `submit_batch` run before anything is reserved, loaded or sent: the request's shape, the mode, and the documents against the configured limits. It touches no ledger, key or network, so an app can pre-screen a request, or each batch item, without repeating the counting rule. `submit_batch` checks every item before it reserves. One item that fails refuses the whole batch with `BatchItem { index, custom_id, error }`. `index` is the item's position in the submitted list, `custom_id` its key, and `error` the check's own error. Its `kind()` is the inner error's kind.

## Stop reasons and model refusals

`Completion::stop_reason` is an `Option<StopReason>` (`stop.rs`), set by the adapter, so an app matches a variant and never a vendor string. The variants are `EndTurn`, `MaxTokens`, `StopSequence`, `ToolUse`, `Refused`, and `Other(String)`, which carries a word the adapter does not map, verbatim. `None` means the provider reported nothing.

A model refusal is a completion, not an `InferenceError`: the usage was billed and is settled. A single call returns `Ok(Completion)` with `stop_reason: Some(StopReason::Refused)` and `Completion::refused()` true. A refused batch item returns `Err(ItemError::Refused(completion))`, which holds the same `Completion` type with the same `stop_reason`. In `Structured` mode a refusal's text is an explanation, not JSON, so it is not parsed: `structured` is `None`, and the call is never `MalformedResponse` for that reason.

The mapping per adapter:

| Provider word | Reference adapter | rig-core adapter |
| --- | --- | --- |
| `end_turn` | `EndTurn` | `EndTurn` |
| `stop_sequence` | `StopSequence` | `EndTurn` (rig folds it into its `Stop`) |
| `pause_turn` | `Other("pause_turn")` | `EndTurn` (rig folds it into its `Stop`) |
| `max_tokens` | `MaxTokens` | `MaxTokens` |
| `model_context_window_exceeded` | `Other(..)` | `MaxTokens` (rig's `Length`) |
| `tool_use` | `ToolUse` | `ToolUse` |
| `refusal` | `Refused` | `Refused` (rig's `ContentFilter`, with the explanation in its `error`) |
| any other word | `Other(word)` | `Other(word)` |
| absent | `None` | `None` |

`tests/refusal.rs` checks the refusal and unknown-word rows against the double for both adapters, for a single call, a structured call and a batch item.

## Retries and errors

429, 5xx, timeouts and transport failures are retried with doubling backoff, at most `RetryPolicy::max_attempts` times. A `retry-after` in seconds replaces the backoff, capped at `max_delay`. Any other 4xx returns `Rejected` at once. A malformed body returns `MalformedResponse` at once, because the call may have been billed. Each outcome is its own variant of `InferenceError`, carrying the attempt count where it applies.

No error carries a response body, a prompt, document text or the key. A JSON parse error is described by category and position only, because serde_json's own message can quote its input.

## Credentials

`CredentialSource::load` returns an `ApiKey`, which zeroes its memory on drop and prints as `<redacted>`. The interim `SealedFileSource` reads master keys through `melt_cred::keyfile` and an envelope written by `melt_cred::kms` from a second file. Both files must be private to their owner: a missing file or one that group or world can read is refused. When melt-cred's leases land, a lease source replaces this one behind the same trait. A refused lease has its own variants, never `Io`: `CredentialError::LeaseTtl` names the requested and the allowed lease time, and `CredentialError::Lease` carries the lease error's text. Only a real file problem reads as a sealed key file error.

## Telemetry

Each operation emits exactly one span row: `melt.inference.call` (with the mode as an attribute, so a citations call is one of these), `melt.inference.batch.submit`, `.batch.poll`, `.batch.cancel`, `.batch.settle` and `.batch.adopt`. Attributes are names, counts and micro-units: `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, and `superfield.inference.reserved_micros`, `settled_micros`, `released_micros`, `attempts`, `items`, `over_cap`. No prompt, document text, quote, response text or header is ever an attribute. A failed operation adds the exception attributes and the error dimensions, and emits one ERROR log row. Every row passes `anomaly::conventions::check_span` or `check_log` in `tests/telemetry.rs`.

Every batch span names `gen_ai.request.model`: submit, poll, cancel, settle and adopt. Its value is the batch's distinct models, sorted and joined by commas. The models travel in the batch record (`BatchRecord::models`), so an adopted batch's spans name them too. A record stored before that field existed adopts with the value `unknown`.

A span joins the caller's trace when the client has a parent `melt_http::TraceContext`. `ClientConfig::parent` sets one for every operation of a client. `InferenceClient::with_parent(parent)` returns the same client in that trace for one unit of work, such as one queue task. It shares the ledger, cap, provider, credentials and HTTP client, so the spend cap still holds across every view. With a parent, each span takes the parent's trace id and sampled flag, its `parent_span_id` is the parent's span id, and the outgoing request's `traceparent` carries the parent's trace as a child of that span. `parent_from_traceparent` turns a stored W3C version 00 `traceparent`, such as a task's, into a parent. It returns `None` for anything malformed, and the client then starts a new trace. With no parent, behaviour is unchanged: each operation starts its own trace with no parent span. `tests/trace_join.rs` holds both.

Defeat run, 6 November 2026: with `InferenceClient::open` passing `None` in place of the configured parent, `a_call_with_a_parent_joins_the_parents_trace` fails at the trace id.

## Accounting

Rates are micro-units per million tokens for input, output, cache reads and cache writes. A cost sums every term first, then divides by a million and rounds up once. An estimate is the input estimate at the input rate plus the request's maximum output tokens at the output rate. The input estimate is the caller's, or one token per three bytes of every text the request carries, which over-reserves for English text.

## Grounding and spend

### Quote grounding

`grounding::check_quotes(source, output, quote_paths)` is a pure function. The caller names the quote fields of a structured output as JSON pointers, on the request's `quote_paths`. One fold is applied, identically, to the source and to every quote (`grounding::normalize`): each Latin ligature U+FB00 to U+FB06 becomes its plain letters (ff, fi, fl, ffi, ffl, st, st), and every Unicode whitespace character is removed. Nothing else is folded. Case, punctuation, curly versus straight quotes, accents and Unicode composition forms all stay significant, and no NFKC or other Unicode normalization runs. A quote is grounded only if its folded text is a non-empty exact substring of the folded source. Each pointer gets one entry: `Grounded` with `offset` and `end`, the byte range of the matched passage in the source the caller passed (a match that starts or ends inside a ligature covers the whole ligature), or `Ungrounded` with the pointer, the quote as the model wrote it and a reason (`NotFound`, `Empty`, `NotAString`, `PointerMissing`). The fold keeps a byte map back to the caller's source while it runs, so the range is never an offset into the folded text (`docs/decisions.md`, 2026-11-20). A pointer that selects an array reports each element under its own indexed pointer.

`InferenceClient::structured_grounded` returns the output unchanged with its report. A response with an ungrounded quote is `Ok`, with the failing entries visible. The client never drops, rewrites or retries because of a failed quote, and the call's usage is settled either way. The caller decides whether to reject.

### PDF text

A caller that grounds quotes from a PDF needs the PDF's text as the source. `pdf::extract_text(bytes, &PdfLimits)` returns it. The parser is bought, `lopdf` (`docs/decisions.md`, 2026-11-05 and 2026-11-06), and Melt bounds it, because the bytes are untrusted input. In order: input over `max_bytes` (32 MiB by default) is `TooLarge`, before any parsing. Every Flate stream is inflated into one budget of `max_inflated_bytes` (256 MiB) before the parser runs, and a file over it is `TooMuchContent`. An LZW filter, even with `#xx` escapes in its name, is `UnsupportedFilter`, because the parser inflates LZW without a bound. A file with an encryption dictionary is `Encrypted`, even when its user password is empty. Unreadable bytes, no pages, a page that names a content stream the file does not hold, or a parser panic are `Malformed`. More than `max_pages` (600) page objects is `TooManyPages`. Text over `max_text_bytes` (16 MiB) is `TooMuchContent`. Pages with no text, such as a scan, are `ImageOnly`. A font the parser cannot decode drops its own text and keeps the rest. When no text is left and a font failed, the result is `Malformed`. Parsing runs on its own thread, and past `timeout` (60 seconds) the call returns `TimedOut`. No error carries document text.

The text comes back as the parser lays it out, Latin ligatures included. Extraction folds nothing. `check_quotes` folds ligatures and removes whitespace on both sides, so a quote written with plain letters grounds against a ligature in the text, and a quote that runs across a line break grounds whether the model wrote a space there, none, or more than one. The parser writes a break for `T*`, `'`, `"` and the end of a text object. A line placed only by `Td`, `TD` or `Tm` gets no break, and with whitespace removed a quote across it grounds too. Hyphenation at line ends and text drawn out of reading order are not repaired: a quote that crosses one of them is `NotFound`, which is the safe direction.

### Citations and structured output are separate modes

The request has one `mode` field, so citations and a structured output cannot both be set through `InferenceRequest`. `RequestSpec`, the flat form a caller fills in or deserializes, can name both, and `RequestSpec::build` refuses the pair with `InferenceError::CitationsWithStructuredOutput` before any spend reservation, credential load or network traffic. Its message names both options and says to send two requests. There is no combined mode and no fallback that drops one. A caller who wants both runs two requests, and the ledger prices them separately. A provider that does not declare a mode returns `UnsupportedMode`, a different error, so the two cases cannot be confused. In `Citations` mode the documents are sent with citations enabled and the response decodes into text plus `Citation { document_index, cited_text, location }` entries.

### Spend reservation lifecycle

1. Reserve. At submit the client estimates each item and, in one critical section, checks `estimate + already_reserved + spent <= cap`. If not, it returns `CapRefused` with all four numbers and sends nothing. Single calls take the same path, so a call made while a batch holds a reservation counts that reservation.
2. Settle. When results arrive each item is settled at the usage the provider reported. Its reservation is removed and its actual cost is added to spent. Failed, errored, canceled and expired items settle at what the provider reported, zero when none.
3. Release. The unused remainder of each reservation returns to the headroom. When a batch is settled, nothing stays reserved for it.
4. Overrun. When an item's actual cost passes its reservation, the actual cost is recorded as spent and the result carries an `OverCap` flag. It is never hidden and never clipped. Later submissions are refused only by the normal cap rule.
5. Cancel and drop. Cancel releases after the provider confirms the batch ended, and settles the items that already ran. A dropped handle keeps its hold so the cap stays conservative, and `outstanding_reservations()` lists it by batch id with its reserved amount.

The ledger and its reservations are in process memory only. A batch can run at the provider for up to a day. Without a durable ledger, a process that restarts and does not adopt its batch handles can pass the cap. To close that gap inside this scope, a `BatchHandle` serializes to a small record (the provider batch id, the micro-units reserved per item, the submit time, and the distinct models the items asked for). The app stores it however it likes and calls `InferenceClient::adopt_batch` after a restart. Adoption re-registers the reservation and refuses with `CapRefused` when it would pass the cap. The app, not Melt, owns that durability. Open question for the owner: should Melt own a durable reservation store for batches, which would reopen the out-of-scope durable ledger and need a migration, or should batch submission be refused unless the app supplies a persistence callback?

## Testing against the model-service double

`melt_test::model::ModelDouble` is the supported model-service test helper for apps. It is a `melt_http::Server`, on a loopback port by default, that speaks the Messages-shaped wire: single calls and Message Batches (submit, poll, cancel, results). It records every request it receives, method, path, headers and body, byte for byte. An app adds `melt-test` as a dev-dependency, pinned the way `new.md` (Pinning) pins every melt line, at the same tag as its other melt crates. It points `ClientConfig`'s base URL at `ModelDouble::url()` and runs its real `InferenceClient` over real HTTP. Nothing in the client is replaced. The helper exists from the first `melt/v*` tag cut after this section was written.

```toml
[dev-dependencies]
melt-test = { git = "<the melt git source>", tag = "<the app's melt tag>", version = "0.2.0" }
```

```rust
use melt_test::model::ModelDouble;

let double = ModelDouble::start().await;
double.load_results_file("tests/fixtures/batch_results.jsonl")?; // a recorded results file, in any order
// build the client with `double.url()` as its base URL, then submit, wait and fetch the batch
let submitted = double.requests()[0].json(); // the exact batch request the client sent
```

`load_results` and `load_results_file` read a recorded Message Batches results file, one `{"custom_id", "result"}` object per line. Each line's result is served for its custom id, and the results are served in the file's own order, which need not be the submitted order. A malformed line is refused with its line number. `push` queues a reply for the next single call. `push_batch_create` queues a reply for the next batch create, such as a 400 or a 529 that rejects the whole batch. A queued batch-create reply is served as it is and creates no batch, and the default 200 returns once the queue is empty. `with` reaches the rest of the state: queued single-call replies, polls before a batch ends, per-item results, and which items a cancel leaves as already run.

A consumer's dev run can serve the double on its own, without a script for each document. `ModelDouble::start_on(addr)` binds the address the caller gives and returns the bind's error when it cannot, such as for an address in use. It never serves anywhere else. Port 0 takes a free port, which `ModelDouble::addr` then names. The double checks no key, so a loopback address is the intended use. It keeps every recorded request, batch and undeleted file in memory, so a long run grows. A consumer can drain `State::requests`. Batches and files stay. `load_default_result_file` (or `load_default_result` on text) loads one default answer: a JSON file valid against the consumer's output schema. The double checks only that it is JSON, never the schema. Text that is not JSON is refused with its line number, and the earlier default stays. Every batch item with no scripted result then succeeds with the file's text, unchanged, as the one `text` block of its message. A scripted item, from `State::item_results` or a loaded results file, keeps its script. A canceled batch still cancels its unscripted items, except those named in `ran_before_cancel`. Without a default an unscripted item still answers the text `answer <custom_id>`. The default does not reach single calls, which `default_call` and `push` answer.

The usage of an unscripted item that succeeds is fixed, so a consumer can price it: `input_tokens` 10 and `output_tokens` 5, with no cache tokens. It does not depend on the request or on the answer. Only a test that changes `State::item_usage` changes it.

`melt-test`'s `tests/model_double_dev_run.rs` covers the given address and the default result. Defeat runs, 4 December 2026: with `start_on` binding an ephemeral port instead of the given address, `the_double_listens_on_a_given_address` fails. With the default answer ignored, `an_unscripted_batch_item_gets_the_default_result_and_a_scripted_one_keeps_its_script` and the refused-default test fail. With the default overriding scripted items, the first of those two fails.

The double serves the Files API too. `POST /v1/files` reads the one multipart part named `file`, keeps its name, media type and bytes under a new id `file_<n>`, records the request as it does every other, and answers 200 with `{"id", "type": "file", "filename", "mime_type", "size_bytes", "created_at"}`. `DELETE /v1/files/{id}` answers 200 with `{"id", "type": "file_deleted"}` for a held file, and 404 for an unknown or already deleted one. `ModelDouble::files()` returns the held files. On `POST /v1/messages` and on each item of `POST /v1/messages/batches`, the double answers 400 when a `container_upload` names a file it does not hold, or when a request has a `container_upload` and no `code_execution` tool in `tools`. It accepts `image` blocks and the tool. A reply queued with `push_batch_create` is served before the batch item checks run. A reply queued with `push` is served only after a single call passes them. The assumption is that the live API refuses those two cases too, so the 400 keeps a consumer from shipping a request the live API would refuse. `code_execution_message(text, input, output)` returns a reply with a `server_tool_use` block, a `bash_code_execution_tool_result` block and a final `text` block, for decode tests. `melt-test`'s `tests/model_double_files.rs` and melt-inference's `tests/image_and_files.rs` cover these routes and checks.

melt-inference's own tests use this one copy through `tests/common/mod.rs`, which holds only the client wiring they share. `tests/batch_recorded.rs` loads a shuffled recorded results file and gets each item by custom id, and asserts the recorded batch request.

Defeat run, 4 November 2026: with the double no longer recording requests, `a_recorded_shuffled_results_file_gives_each_item_by_custom_id` fails at the recorded requests, and all three request-bytes tests in `tests/request_shape.rs` fail.

`melt-test`'s `tests/model_double_batch_create.rs` queues a 400 and a 529 for batch create. The first two creates get them and leave no batch, and the third gets 200 and creates `batch_0001`. Defeat run, 12 November 2026: with the double ignoring the batch-create queue, the test fails at the first create, which gets 200 instead of 400.

## Dropped

- Streaming token output. Calls read the whole body.
- A shipped vendor adapter other than the provisional rig-core one. The reference adapter is for the test double.
- Citations through the rig-core adapter. Its non-streaming citation decoding was not verified, so it does not declare the mode.
- A durable spend ledger and any migration.
- Unicode composition folding in grounding, and any automatic retry or repair of an ungrounded quote.
- melt-cred leases, socket and audit. The sealed file is the interim source.
