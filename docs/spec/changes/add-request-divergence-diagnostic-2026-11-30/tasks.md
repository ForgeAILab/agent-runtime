---
created_at: 2026-11-30T09:37:03Z
updated_at: 2026-11-30T21:56:23Z
completed_at: 2026-11-30T21:56:23Z
---

# Tasks

## 1. Request divergence diagnostic
- [x] 1.1 Add the divergence type (change kind, shared-prefix segments and tokens, predecessor segment count, and per side of the break an optional fragment kind and optional safe fragment ID) and a pure function computing it from two ordered segment lists. Unit tests: appended, changed, removed, inserted, moved, empty predecessor.
- [x] 1.2 Add optional `request_divergence` to `RuntimeEvent::CachePlanChanged` (serde default, skipped when absent). Update the event schema conformance in the testkit.
- [x] 1.3 Compute it at both `CachePlanChanged` emission sites against the last provider-committed plan, or the restored previous cache plan after a resume. Keep it out of fingerprints, cache identity, persisted state, and checkpoint revisions.

## 2. Append-only regression test
- [x] 2.1 Fake-provider session test: several tool-loop requests with `write_todos` revisions and a large tool output; assert every request reports `appended` except the expected breaks, and that those breaks name the right fragment kind.
- [x] 2.2 Same session under a cap that forces one compaction: assert one `changed` divergence at the bounded tool result, then `appended` again on the following requests (memo replay).

## 3. Compaction rescue target (dropped)
- [x] 3.1 Dropped before release (2026-11-30): the owner declined evicting history beyond the input budget, because retained context matters more to model quality than the repeated compactions cost. The low-watermark rescue and its unit test were reverted; the rescue keeps its v0.13.0 behaviour.

## 4. Verification
- [x] 4.1 `cargo test` for the touched crates; clippy with `-D warnings`.
- [x] 4.2 Smith build against the local runtime; Smith fixture regeneration for the new event field; Smith tests. Smith needs `request_divergence: None` in its exhaustive event sample (`smith-runtime/src/client.rs`); Smith's `SmithEventKind::CachePlanChanged` must also declare `request_divergence` (its serde projection drops undeclared fields); with it, 5 headless fixtures regenerate (goal mode shows `changed` at `harness:persistent-goal`). 3,417 passed, 0 failed before the projection change.
- [x] 4.3 Short luna canary with `attribute.py`: the diagnostic's breaks match the provider-observed misses. 32K file-suffix (2026-11-30): every compaction break reported as `changed` at the first segment the compaction rewrote (a history message or a tool result); two provider misses on requests reported `appended` (server-side); that canary ran the dropped low-watermark rescue (task 3), which fired once. Details in the Smith harbor report `canaries-cache-fix.md`.

## Implementation findings

The diagnostic now compares fragment IDs and a separate `wire_hash`: the
`FragmentContent::fingerprint()` plus kind for non-message content, where kind
determines rendering. It excludes identity, placement, revision, cache class,
conversation group, and pairing metadata. `content_hash` and all existing
fingerprint calculations remain unchanged. Older saved cache segments omit
`wire_hash` and fall back to `content_hash`. Because `Fingerprint` has no
`Default`, legacy `PlanSegment` deserialization uses a local serde default
function returning the empty-content fingerprint.

Task 2.1: cap 10,000, six requests, four todo revisions, a large tool result,
no tool activation or compaction. Request 1 has no predecessor; requests 2–6
all report `appended` (previous kind absent, current kind `history`). Exchange
aging therefore no longer creates diagnostic breaks.

Task 2.2: cap 900, exactly one compaction. Request 1 has no predecessor;
requests 2–4 report `appended` (absent → `history`); request 5 reports `changed`
at `history:4` (`tool_result` → `tool_result`); request 6 reports `appended`
(absent → `history`). Provider requests 5 and 6 contain identical bounded
results, verifying memo replay.

Fingerprint audit: `ContextPlan::fingerprint`, `cache::local_key`, and
`CachePlan::fingerprint` hash explicit fields and exclude `wire_hash`.
Planner cache-identity projections and runtime manifest projections still use
`content_hash`; protected request digests serialize `ProviderRequest`, which
contains no segments. Regression tests vary only `wire_hash` and confirm
unchanged plan/cache fingerprints, local keys, and stable-prefix reuse.
No state/checkpoint revision constants were changed.

Verification uses `target/runtime-tests` as TMPDIR and four Cargo build jobs.
Final verification: context/core/testkit 1,071 passed and one testkit doctest
failed with E0460 (dependency metadata replaced during concurrent Cargo builds).
The isolated `cargo test -p agent-runtime-testkit --doc` retry passed that one
doctest: 1,072 distinct tests passed overall, zero unresolved failures, zero
ignored. The environment-sensitive pinned-writer test passed in this run.
Runtime: 673 passed, zero failed, zero ignored. Workspace clippy with warnings
denied passed after removing an unnecessary clone in the new legacy test;
that test also passed its targeted rerun. Formatting and strict spec validation
passed. Logs are retained under `target/request-divergence-verification/`.
Tasks 4.2 and 4.3 remain outside this runtime-only follow-up.
