# forgectl consumer finding: no dependency across plans

Date: 4 November 2026.
Reviewer: Claude (Opus 5.5), from the carbonext-infra session.
Base: monorepo trunk `fe81d5d1`, forgectl 0.19.0.
Feature: `forgectl-external-plan-dependency` (group `consumer-findings`).
Companion review: `melt/docs/code-review/2026-11-04-carbonext-consumer-review.md`.

## Finding

A consumer repository has its own forgectl plan. Its features often wait on a feature in the monorepo plan, such as a Melt capability. `forgectl add-dependency <feature> --depends-on <feature>` takes a feature of the same plan only. No external or cross-plan dependency kind exists.

## Effect

carbonext-infra records each upstream blocker as text in a handoff note and an acceptance criterion. `forgectl next` does not see that text. It can hand out a feature whose upstream blocker is still open. The merge gate cannot refuse a feature whose upstream blocker is open.

## Want

An external dependency kind, such as `--depends-on <plan-or-repo>:<feature-id>`, that `next` and `check-merge-ready` respect. If that is out of scope, a documented pattern that consumers follow the same way.
