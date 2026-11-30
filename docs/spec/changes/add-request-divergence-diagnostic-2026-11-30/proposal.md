---
created_at: 2026-11-30T09:36:21Z
updated_at: 2026-11-30T21:56:23Z
---

# Proposal: Report where each request diverges from the last

## Why

v0.13.0 fixed the two causes that made up 81% of Smith's uncached input on
the 2026-11-29 gpt-5.6-luna prog-bench run. The next fixes need per-request
evidence the runtime does not emit.

1. **The cache diff cannot see history.** `CachePlan` compares only the
   leading `Stable`-class segments. On Anthropic `preserved_prefix_tokens`
   reads 3,729 on every request of a session; on ChatGPT it tracks the system
   prompt and tools. A compaction, a tail notice, or a rewritten tool result
   never appears in it. Today the only way to attribute a miss is to infer it
   offline from provider usage (`attribute.py` in the Smith harbor reports),
   which cannot name the fragment.
2. **Nothing checks that a session's requests stay append-only.** Every
   regression found so far (the todo plan ahead of history, per-request
   recompaction) was found by a paid benchmark run.

## What Changes

- `RuntimeEvent::CachePlanChanged` gains an optional `request_divergence`:
  where this request first differs from the previous provider request of the
  session, over every plan segment in plan-segment order regardless of cache
  class. It carries the change kind (`appended`, `changed`, `removed`,
  `inserted`, `moved`), the shared-prefix segment count and estimated tokens,
  the previous request's segment count, and for both sides of the break the
  fragment kind and the ID when it passes the existing safe-identifier
  projection. Both sides are needed: a tool appended to the tool list breaks
  at the first history segment, and a tail notice breaks where new history is
  inserted ahead of it. The
  predecessor is the last plan that crossed the provider boundary; after a
  resume, the restored previous cache plan. It is diagnostic only.
- A deterministic test drives a multi-request session through the testkit
  fake provider (tool loop, `write_todos` revisions, a large tool output) and
  asserts that each request appends to the previous one, except where a
  compaction or an activation is expected to break the prefix, and that the
  diagnostic names those breaks.

## Not in scope

- Repeated compaction under small caps. When the structural stages cannot
  reach the low watermark, `compact_for_budget` evicts conversation groups
  only until the request fits `input_budget`, so the budget is crossed again a
  few requests later and each crossing is a cache miss. An earlier draft of
  this change evicted to the low watermark instead; the owner declined it
  before release (2026-11-30) because retained history matters more to model
  quality than those misses cost. The rescue keeps its v0.13.0 behaviour.

## Impact

- Affected spec: `context-management`.
- Affected code: `agent-runtime-core` (`event.rs`), `agent-runtime-context`
  (`cache.rs`, `fragment.rs`, `plan.rs`), `agent-runtime`
  (`agent/planning.rs`, `agent/driver/provider.rs`), `agent-runtime-testkit`
  (event schema conformance).
- Breaking: new public fields on `RuntimeEvent::CachePlanChanged`
  (`request_divergence`), `PlanSegment` and `SegmentFingerprint` (`wire_hash`).
  Ships as 0.14.0, batched with any other runtime change from the same
  measurement round.
- No change to cache identity, plan fingerprints, provider wire output,
  canonical cache metrics, or checkpoint revisions. `wire_hash` is serialized
  in the persisted previous-cache record (optional; records from older
  runtimes load without it and older runtimes ignore it).
- Plan-segment order is not provider wire order (ChatGPT sends tools in a
  separate field; Anthropic folds system messages into `system`). The
  diagnostic and the test cover the canonical request; adapter wire order is
  out of scope.
