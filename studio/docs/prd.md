# Product Requirements Document

> **Product:** Superfield Studio — a system for producing, experimenting on, and grading business applications built by agents.
> **Note on method:** Authored per the `superfield-prd` skill (interview → synthesize → violation-check). Interview answers were pre-filled from the project whitepaper and prior product discussion. This revision makes the product's two deliverables explicit and names the Operator Console as a first-class surface.

## 1. Problem Statement

Most business applications resemble one another: they are bounded collections of entities, list and detail views, forms, actions, roles, and simple workflows, and their excellence comes from the quality of the design system rather than from bespoke code. When applications are produced by agents rather than written by hand, two needs dominate:

1. Operators need agents to produce complete, attractive, working business applications from a task description — including interface surfaces that are assembled at the moment they are needed, for information that was not anticipated in advance.
2. Operators need to know, objectively and quickly, whether what an agent produced is actually good and actually finished — because agents can propose far more variations than anyone can inspect by hand.

Today, producing a business application requires hand-coding, and judging whether the result is correct and on-design requires manual review. This is slow, inconsistent, and does not scale to agent-speed generation. Superfield Studio lets agents generate, experiment with, and be automatically graded on business applications, so operators get correct, well-designed software at the speed agents can produce it.

## 2. The Two Deliverables

This product is two cooperating things, built in the same repository. Everything else in this document serves one or both. The normative wire contract referenced below is specified in `docs/protocol.md`; this PRD states requirements and defers all wire-format detail to that document.

1. **Chord — the Superfield UI protocol** — a language-neutral wire contract for generative, server-driven interfaces. Its normative artifacts live under `chord/` (the schema, the capability registry, the transport frames, the conformance-vector format) and hold **no implementation code**. It is designed to be the durable asset, in the same sense that the Language Server Protocol or the Model Context Protocol is the durable asset rather than any one implementation. Chord is **bidirectional**: a domain description (the spec) travels *downstream* to a client, which renders it from a bounded vocabulary of interface building blocks bound to real data; and *upstream* the client reports back observations of what actually rendered — structure, pixels, and diagnostics — which is what makes the protocol agent-native. The protocol is the product; any conformant client, in any language or runtime — web, WebAssembly, native mobile — is a first-class participant that reaches conformance by reading `chord/` alone. Its reference implementations — the TypeScript server core `server/` and the Alpine.js client `chord-client-js` today (the Lit `fabric/` client they superseded has been retired, #74), with an independent Rust server `chord-server-rs` now built as the cross-language proof — are implementations of the protocol, not the protocol itself. Authority always remains with the application's server; a client changes what is shown and attempted, never what is permitted.

2. **Vamp — the harness, conformance suite, and evaluation** — the reference conformance tester and grader for the Chord protocol. It drives generated applications the way a user would, runs many variants in parallel, captures observable evidence upstream, and grades each variant on two independent axes — quality and completeness. The conformance suite is a body of golden `(spec → expected observation)` vectors that any independent client can be run against to prove it speaks the protocol correctly. The example fixtures supply the seed *spec halves*; each is now paired with a committed expected-observation half, and a standalone conformance runner that an independent client — in any language — can be pointed at ships alongside them, so a second-language implementation is graded purely through the wire. The harness is not merely a grader: it is the reference conformance tester, and it is what lets an operator trust a ranking without re-inspecting every variant by hand. The grading corpus it accumulates is designed to compound as tasks and verdicts accrue; today it is seed-stage.

The **Operator Console** — where an operator defines tasks, watches variants side by side, reviews grades and evidence, and approves promotions — is itself an application delivered over the Chord protocol and exercised by the Vamp harness. The product holds its own control surface to the same standard it holds every generated application: on-design, accessible, and graded.

**Product boundary — protocol and conformance, not one codebase.** The product is the Chord protocol plus its conformance suite; the reference implementations (`server/`, `chord-client-js`, with `fabric/` retired in #74) realize it, and the JS validator is one implementation of a language-neutral schema. The Vamp harness is the reference conformance tester and grader that drives and observes generation over the protocol. Vamp depends on Chord but is not itself the product; the `chord/` contract and the conformance vectors are what is designed to endure, independent of any single codebase — and the Operator Console and every generated application are made of the protocol.

## 3. Goals and Success Metrics

- **Generate from intent.** An agent can turn a task description into a working business application without a human writing code. *Metric:* share of tasks that yield a runnable application that passes completeness grading on first or second attempt (provisional target: ≥70% of baseline-archetype tasks pass completeness grading by the second attempt; to be revised with data).
- **Experiment in parallel.** An operator can have many variants of an application produced and observed side by side, and discard the weak ones quickly. *Metric:* number of variants an operator can run and compare per session, and time to add or drop a variant (provisional targets: ≥20 concurrent variants per session; adding or dropping a variant in under one second; to be revised with data).
- **Grade quality and completeness, separately and with evidence.** Every variant receives a quality score and a completeness score, each backed by observable evidence. *Metric:* every completeness verdict is backed by an executed check, not by appearance; agreement between automated grades and operator judgment.
- **Generative, operable interfaces.** An agent can add an interface surface to a running application that another actor can immediately see and operate. *Metric:* a second actor can drive a newly generated surface end to end (the baseline acceptance scenario, §6).
- **One description, many surfaces.** A single application description delivers to more than one surface, each purpose-designed rather than a single layout reflowed. *Metric:* the same application renders a desktop and a distinct mobile surface from one description without diverging the underlying model.
- **Resilient rendering.** A generated application continues to render and remain readable when connectivity is lost. *Metric:* applications render from cache without a live connection (read/view only).
- **On-design by construction, well-composed by grading.** Generated interfaces — including the Operator Console — are assembled only from design-system components, so atom-level accessibility and design conformance are guaranteed by construction: they are conformance requirements, and an agent cannot emit an off-brand or inaccessible building block. Good *composition* is not guaranteed by construction — a legal spec can still compose those components poorly — so composition quality is graded by the evaluation layer, which ranks poorly composed variants down rather than gating them out. *Metric:* accessibility and design-conformance checks pass for every generated surface and for the console itself; composition quality receives an eval score on every variant and correlates with operator judgment.
- **Run, watch, and preview from one entry point.** An operator can start a generation attempt from a single task description and watch the agent build the application in real time, then preview a published version of the result. *Metric:* an operator can launch an attempt, observe it live as the agent works, and open a specific published version — all without writing code or rebuilding.
- **Protocol, not one codebase.** The product is the Chord protocol and its conformance suite, not any single implementation: an independent client or server, written in any language, can be proven to speak Chord by passing the Vamp conformance suite — reading the `chord/` contract alone, never importing reference code. *Metric:* an independent implementation that shares none of the reference code passes the `(spec → expected observation)` conformance vectors — same accept/reject verdicts and the same rendered-observation shape — and Vamp introduces no interface vocabulary of its own. The Rust server `chord-server-rs` has shipped as the first cross-language proof of this.
- **Steer a generation while it runs.** An operator can converse with an in-progress generation and redirect the agent toward a desired change, rather than only launching an attempt and waiting for it to finish. *Metric:* an operator can change the direction of a running attempt mid-flight and watch the attempt take up the steer without restarting it.
- **Annotate to request a fix.** An operator can point at a specific part of a generated interface, attach a note, and send it as a targeted change request that drives a fix. *Metric:* a note attached to a specific part of a surface produces a corresponding, scoped change to that part.
- **Watch the reasoning across parallel attempts.** An operator can watch the agent's reasoning as it works and switch between several attempts generating in parallel. *Metric:* an operator can follow the reasoning of any running attempt and move between concurrent attempts without losing either one's progress.
- **One operable experience, live or saved.** Previewing a saved version of a generated application is the same live, operable experience as watching one being generated — there is no second-class preview. *Metric:* an operator can move between live attempts and saved checkpoints in one place, a saved checkpoint is as interactive as a live attempt, and a steered preview can be turned into the saved version of record without rebuilding it elsewhere.

## 4. User Roles

- **Operator** — a person who defines tasks, runs experiments, reviews ranked results, and decides which generated surfaces become standard. Works through the Operator Console. Can create tasks, view all variants and grades, and approve or reject promotions.
- **Generator Agent** — an actor that produces or extends an application from a task, within the scope it is granted. Can propose application descriptions and interface surfaces; cannot widen its own permissions or those of end-users.
- **Collaborator Agent** — an actor that operates a shared application alongside other actors, including surfaces another actor created. Can read and manipulate shared application state within the session it joins.
- **Evaluator Agent** — an actor that runs experiments against applications and produces quality and completeness grades with evidence. Can drive applications and read their observable state; cannot alter the grading rules of a task it is executing.
- **Application End-User** — a person who uses a generated application (for the baseline, a collaborator editing documents). Access follows the generated application's own roles (for example, viewer and editor). Generated interfaces never change what this user is permitted to do.

<!-- SCOUT(studio-token-gate-origin-and-baseline) DOC: 'join as vouched actors' becomes 'join with a one-time server-held vouch secret'; the operator token-gating sentence stays. -->
These personas map onto Chord's wire and spec roles (protocol §8): the Operator holds the token-gated `operator` wire role; Generator and Collaborator agents join as vouched actors carrying `editor`-class roles; anyone observing without authority holds the `watch` role; and the Application End-User is expressed in the generated application's own spec-level roles (for example `viewer` and `editor`). In every case the server stamps identity and enforces the role — a client's claim is never authoritative.

Authorization for end-users is governed by the application and its server, not by any generated interface. A generated surface can change what is shown or attempted, never what is permitted.

## 5. User Stories

- As an **Operator**, I want to describe a business application and have agents produce it, so that I get working software without writing code.
- As an **Operator**, I want several variants produced and graded side by side in one console, so that I can choose the best one quickly and discard the rest.
- As an **Operator**, I want the console I work in to be held to the same design and accessibility standard as the applications it grades, so that the product proves its own claims.
- As a **Generator Agent**, I want to add an interface surface to a running application for information that was not anticipated, so that the application can present new needs without new hand-built screens.
- As a **Collaborator Agent**, I want to operate a surface that another actor just created in a shared session, so that work produced by one actor is immediately usable by another.
- As an **Evaluator Agent**, I want to grade each variant for quality and for completeness independently, with evidence for each verdict, so that operators can trust the ranking.
- As an **Operator**, I want to start a generation attempt from a single task description and watch the agent build the application live, so that I can follow progress and judge an attempt as it happens rather than only after it finishes.
- As an **Operator**, I want to preview a specific published version of a generated application, so that I can compare versions and share a stable view while newer attempts continue.
- As an **Operator**, I want to steer a generation while it is still running — telling the agent what to change as it works — so that I can guide an attempt toward what I want instead of only launching it and waiting.
- As an **Operator**, I want to point at a specific part of a generated interface, attach a note, and send it as a change request, so that I can ask for a precise fix without re-describing the whole task.
- As an **Operator**, I want to watch the agent's reasoning and switch between several attempts generating at once, so that I can understand what each attempt is doing and follow the most promising ones.
- As an **Operator**, I want previewing a saved version to be the same live, operable experience as watching a live one — moving freely between live attempts and saved checkpoints, and turning a steered preview into the saved version of record — so that no preview is second-class.
- As an **Application End-User**, I want to edit documents together with others and see each other's changes, so that we can collaborate without conflicts or lost work while connected.

## 6. Core Workflows

**Happy path — generate, experiment, grade.**
1. An Operator defines a task with acceptance criteria in the Operator Console.
2. One or more Generator Agents produce candidate applications.
3. Each candidate runs as its own variant, observable in parallel.
4. An Evaluator Agent grades each variant for quality and completeness, attaching evidence.
5. The Operator reviews the ranked variants in the console, keeps the best, and discards the others.

**Steering and review while generating.** While an attempt runs, the Operator can watch its reasoning, steer it in conversation toward a desired change, and annotate a specific part of a generated surface to request a scoped fix. The Operator can switch among parallel attempts, and can open a saved checkpoint as the same live, operable experience as a running attempt — promoting a steered preview to the saved version of record.

**Baseline acceptance scenario — generate-and-manipulate across actors.** (The flagship demonstration of generative, operable interfaces.)
1. A collaborative document-editing application for Markdown documents is running in a shared session with two actors attached.
2. A Generator Agent is asked to add a document navigation interface; it produces a navigation surface bound to the documents' real structure.
3. The navigation surface appears for the second actor through shared session state.
4. A Collaborator Agent operates the navigation — selecting an entry and navigating — with the effect visible to both actors.
5. The Evaluator Agent grades the result: completeness (was the surface added, does it bind to real content, did it propagate, can the second actor operate it end to end, does the resulting state propagate back) and quality (is it on-design, well laid out, accessible, error-free).

**Edge cases / alternative paths.**
- A generated surface is invalid or asks for a capability that does not exist: the system attempts a single repair and otherwise falls back to a safe default presentation of the underlying data, rather than showing nothing.
- Connectivity is lost: the application continues to render previously loaded content for viewing; changes that require coordination with others are unavailable until connectivity returns.
- A generated surface recurs and grades well across many tasks: the Operator promotes it into the set of standard surfaces.

**Promotion workflow.** Recurring, well-graded generated surfaces are reviewed and adopted as standard surfaces, after which they are stable and reused rather than regenerated.

## 7. Entity Lifecycle

- **Task** — *defined* → *running* → *graded* → *closed*.
- **Application** — *described* → *rendered* → *graded* → (*kept* | *discarded*); a kept application may be *extended*.
- **Variant** — *created* → *observed* → *graded* → (*retained* | *dropped*).
- **Generated Surface** — *proposed* → *validated* → (*repaired* | *fallback*) → *shared* → *operated* → (*promoted* | *retired*).
- **Standard Surface** — *candidate* → *reviewed* → *adopted* → *retired*.
- **Document** (baseline application) — *created* → *edited collaboratively* → *saved* → *archived*.
- **Grade** — *pending* → *quality-scored* and *completeness-scored* (independently) → *reported*.

## 8. Integration Needs

Capability categories only.

- **Live collaboration / shared-state synchronization** — multiple actors observe and change the same application state in real time.
- **Application execution and observation environment** — a controlled environment that renders applications, exercises them as a user would, and captures visual and structural evidence of what happened.
- **Generative and evaluative intelligence** — a capability that produces application descriptions and interface surfaces, and that judges quality and completeness.
- **Durable storage** — persistence for application descriptions, the accumulated grading corpus, and captured evidence.
- **Identity** — authentication for operators and for end-users of generated applications.
- **Agent tool/resource profile (MCP)** — the protocol is exposed to agents as a Model Context Protocol profile, so an agent requests and emits protocol artifacts through standard resources and tools rather than a bespoke interface. This is a *profile* of the protocol, not a separate layer, and it **ships** (`studio/mcp-server.ts`, protocol §8.5/§13): a hand-rolled, newline-delimited JSON-RPC 2.0 server over stdio — **keyless**, no SDK, no new dependency — that binds an already-running hub session and opens no second write path (every mutating tool routes through the same authority-gated session path, C6). It exposes the schema and spec rungs of the context ladder as read resources and `emit-spec` / `apply-action` / `observe` tools; the DOM/screenshot rungs (5–6) remain deferred. The wire-level detail is normative in `docs/protocol.md` §8.5.
- **Protocol profiles** — the same protocol is consumed through profiles (protocol §13), differing only in which channels and gates they use: a **runtime / generative-UI** profile (downstream rendering only, low latency, no evaluation); a **test-time** profile (the full context ladder plus upstream observations and evaluation gates — where the Vamp conformance harness lives); a **dev-time** profile (the Operator Console / developer shell, a human on the same channels: watch, steer, and pick); the **MCP** profile above (shipped — stdio, keyless); and a **headless / agent-consumer** profile, in which an agent consumes the spec directly — entities, actions, roles, state over `/ws` — without rendering it at all, its observations being §6.1/§6.3 state-transition evidence rather than pixels (reference client shipped — `agent/consumer.ts`). Every profile draws on the same protocol resources and tools, exposing the subset its channels need; no profile introduces an interface vocabulary of its own.
- **The context ladder** — what agents consume: one application presented at rising altitudes — intent, design-system rules, schema rules, spec, rendered structure, and screenshot pixels. Agents reason *down* the ladder and verify *up* it; the protocol defines a uniform way to request and emit each rung (these map naturally to MCP resources). The wire-level detail is normative in `docs/protocol.md`.

## 9. Out of Scope

Permanent boundaries of the product, not a roadmap.

- **Offline editing with later reconciliation.** Applications render offline for viewing; making and merging changes while disconnected is not supported. Coordinated change requires connectivity.
- **Unique, bespoke interaction design.** The product assembles applications from a bounded, vetted vocabulary. Pixel-bespoke or novel interaction design that requires escaping that vocabulary is not a goal; a recurring need to escape it is treated as a signal that the case is outside the product. This applies to the Operator Console as well — it is assembled from the same vocabulary, not hand-crafted outside it.
- **Authority changes through the interface.** Generated interfaces never govern authentication, authorization, or which operations a user may perform. The server remains the sole authority boundary.
- **Unbounded runtime behavior.** Interface surfaces never carry free-form program logic; behavior comes only from named capabilities the product already provides.
- **Design-quality rules in the wire contract.** Aesthetic and design-system judgement — what counts as "good", "on-design", "well-composed" — is deliberately *not* part of the normative protocol and is not frozen into its schema. That judgement is owned by the evaluation corpus and versioned independently. The protocol is normative for what is *legal* (the wire format, validation, observations, capabilities, and conformance); design quality is *graded*, never gated by the wire contract. The boundary between the normative core and the eval-owned rules is fixed, not a roadmap item.

## 10. Constraints

- Generated interfaces conform to the design system; design quality is centralized, not re-decided per application. The Operator Console is no exception.
- Generated descriptions are treated as untrusted input; the product enforces a bounded vocabulary and an allowed set of actions regardless of what an agent intends.
- Accessibility is a launch non-negotiable, guaranteed by the shared building blocks rather than per application.
- Every completeness verdict is backed by an executed check that exercised the application; an application that merely loads is not considered complete.
- Experiments are repeatable: the same task and inputs produce comparable results, so variants can be fairly ranked.

## 11. Open Questions

- Which business application archetypes beyond the collaborative document editor should anchor early experiments?
- What approval policy governs promotion of a generated surface into the standard set — operator approval, automated thresholds, or both?
- What turnaround and throughput targets define success for parallel experimentation (variants per session, acceptable time per variant)?
- What evidence must accompany a grade for an Operator to trust it without manual re-inspection?
- Which surfaces beyond desktop and mobile, if any, must one application description target?
- What is the long-term versioning discipline and external-facing name policy of the protocol? The protocol is now named **Chord** (its reference conformance harness is **Vamp**), resolving the internal naming. It already declares a semantic-versioning intent (protocol §12), with `runtimeVersion` carrying only the major version; what remains open is the long-term versioning policy for independent implementations and any public/external branding.
- Who governs additions to the capability registry? Making the registry normative is now **resolved** — it ships as `chord/capabilities.json`, a shared mapping of capability to effect and required authority (Decision D1; protocol §7/§11), so every client and server across languages agrees what a capability (for example `entity.save`) *means* and that the server owns its effect. What remains open is the governance process for adding entries to that registry.
