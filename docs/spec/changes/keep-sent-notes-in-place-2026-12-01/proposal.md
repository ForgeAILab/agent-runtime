---
created_at: 2026-12-01T07:01:57Z
updated_at: 2026-12-01T07:58:25Z
---

# Keep a sent system note where it was sent

## Why

A note that closes a request (the low-budget notice, a todo plan that is not
carried, internal-turn input, goal progress) is contributed again on every
request and rendered after the newest message. On the next request it has
moved: the place where the model read it now holds the model's own response.

Current Claude models bind every thinking block to the request that produced
it, and this account enforces the check (probed 2026-12-01 on Opus 5.5).

- **The failure:** a replayed block whose prefix lost the note fails the request with 400, or is dropped under `drop_block`. So a note costs the reasoning produced after it on every following request.
- **What the API recommends:** a reminder appended after the tool results and never removed.
- **Cost:** the same move rewrites the cache from the note's old position.

## What Changes

- **Runtime planner (`RunPlanner`):**
  - Under `InPlace` placement, it records the closing notes of each request that crosses the provider boundary, with the history position the response will take.
  - It records a closing run only when every note in it is `Public`, and records it whole: the run renders as one message, so keeping part of it would change the bytes where it was read. A run with any other note moves as before.
  - Once history holds an assistant message at that position, the notes become a sent entry, keyed by that message's fingerprint.
  - On every later request, each sent entry whose response still sits at its position is rendered right before that response: in the Conversation lane, with the response's conversation group and cache class.
  - A closing note whose text equals the latest sent copy of the same fragment id is carried by that copy instead of being sent again. A changed note is sent at the tail and becomes a new entry.
  - The ledger persists as redaction-safe session extension state (`runtime.core.sent_notes`) and is restored on resume. An unreadable record is discarded. A host store that keeps only redaction-safe state still returns it; losing it costs a cache rewrite from the earliest kept note on the first request after resume, which the first canary showed (40.7K written) while the ledger was marked sensitive.
- **Context planner:** under `InPlace`, every system message after the first non-system message is in place, not only the closing run. It never counts as a hoisted system block, a changing one never zeroes the boundary, and a stable one that no stable message follows fails closed.
- **Anthropic adapter:** renders every system run after the first non-system message where it stands.
  - After a user or tool-result message and before an assistant message or the end, it becomes one `system` message on models that accept it.
  - Otherwise, or before another user message, it becomes `<system-reminder>` blocks appended to that user message.
  - After an assistant message, it becomes a user message of `<system-reminder>` blocks.
  - The same note therefore renders the same bytes when it closes the request and when it sits in history. Markers follow canonical message positions and never land on a `system` message.

## Impact

- Affected specs: context-management, provider-runtime
- Affected code: `agent-runtime/src/agent/planning.rs`,
  `agent-runtime/src/runtime/state.rs`, `agent-runtime/src/agent/driver/mod.rs`,
  `agent-runtime-context/src/planner.rs`, `agent-runtime-provider/src/anthropic.rs`
- Context: the model sees each sent note where it first read it, plus every later changed copy. Earlier copies stay until compaction removes their turn.
  - The budget notice adds one short copy per request in its window.
  - Goal progress changes only at accounted boundaries.
- Checkpoints: one new extension-state namespace; no revision constant changes. Sessions without the record start with an empty ledger.
- A host that persists no extension state at all pays one cache rewrite from the earliest kept note on each resume.
- Notes that are not `Public` (a sensitive goal, sensitive internal-turn input) keep moving, with today's cost to the thinking produced after them. Smith marks its budget notice `Public`: it is a fixed template plus a token count.
- Released together with `update-anthropic-tail-system` as 0.15.0.

## Not in scope

- Turn-scoped `clear_at` system messages (beta): notes stay billed while they remain in history.
- Hoisting adapters (Gemini) keep today's behaviour; no ledger entries are rendered for them.
