# Vendor error replies

Claude Code `-p --output-format json` envelopes for runs that failed. The test
`tests/vendor_error_classification.rs` feeds each one to `forge_agent::invoke`
through a stub binary that prints it and exits non-zero, then asserts the
failure class and the reported error text.

| File                            | What it is                                                                                                 |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| `claude-session-id-402.json`    | The 22 October 2026 incident reply. `402f` inside the session id was read as an HTTP 402, so a sandbox with no egress was classified cost-exhausted, the claude breaker opened for an hour and twelve features parked. `duration_api_ms` is 0: nothing left the machine. |
| `claude-rate-limit-429.json`    | A real rate limit. The 429 is in the `result` text, where it belongs.                                       |
| `claude-credit-balance-402.json`| A real credit exhaustion: a 402 and the "credit balance is too low" message.                                |
| `claude-no-network.json`        | A second no-egress reply. Its `duration_ms`, `num_turns` and `input_tokens` are 429, 503 and 402 on purpose, and they stand alone inside the envelope, so token matching cannot save this one — only reporting claude's own message instead of the blob can. |

Provenance: the envelope shape, field names and `API Error: …` message format
are Claude Code's own, and the session id in `claude-session-id-402.json` is
the one from the incident. The remaining ids are freshly generated, and the
timings and token counts are representative rather than captured byte for
byte. No fixture carries a credential.
