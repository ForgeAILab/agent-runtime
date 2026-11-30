---
created_at: 2026-11-29T20:30:00Z
updated_at: 2026-11-29T20:30:00Z
---

# Proposal: Keep the provider cache prefix stable under todo updates and compaction

## Why

Smith's 2026-11-29 prog-bench run on gpt-5.6-luna cached 88% of input. Codex
cached 97.8% on the same twelve tasks. Per-request usage traces show three
causes, all in this runtime.

1. **The todo plan sits ahead of the conversation.** `harness:todo-plan` is a
   `Memory`-lane fragment, so every `write_todos` revision rewrites the request
   before the whole history. 27 of the 36 requests that followed a
   `write_todos` call fell back to the 5,760-token base prefix: 1.35M
   uncached tokens.
2. **Estimates are never checked against provider usage.** On gpt-5.6-luna
   the char-ratio sizer ran about 1.45× high: an estimated 255K was a reported
   174K. Compaction therefore began about 80K tokens below the real input
   limit.
3. **Compaction is recomputed from scratch on every request.** Once the
   uncompacted history exceeds the budget, each request re-runs the structural
   stages from the full history. The stages bound the largest tool results
   first, so the bounded set shifts as history grows and the prefix breaks
   again. In Doom, 109 consecutive budget compactions left 3.9M input tokens
   uncached. Codex left 287K uncached on the same task.

## What Changes

- The todo plan is carried by the `write_todos` result that produced it,
  which already holds the whole plan in the append-only conversation. A
  fragment can name its carrier (`ContextFragment::carried_by`: fragment id
  and content fingerprint). While the planner finds that carrier with that
  content, it omits the fragment and keeps the carrier from compaction for
  that plan. When the result is gone (summarized away, or bounded by an
  earlier compaction), the plan is contributed as `Continuation` content in
  `ContextLane::TailContext`, after the conversation.
  A tail plan on every request was measured first: on gpt-5.6-luna, 23 of 55
  requests carrying it reused only part of the previous prompt, against 6 of
  589 with the plan at the front, while Smith's budget notice in the same
  lane caused none. The cause is server-side and unidentified.
- `RunPlanner` calibrates its sizer from provider-reported input. After an
  attempt whose request matches its plan, the ratio of reported input
  (uncached + cached + cache write) to the raw estimate becomes the scale for
  the fragments of that request when they recur, with a 5% safety margin and
  clamped bounds. New fragments keep the raw estimate. One scalar does not fit
  every mix: on Doom, compacted history was overestimated about 3.8× while
  bounded tool results were underestimated. Small or unreported counts leave
  the calibration unchanged. The sizer's revision and confidence are
  unchanged.
- `RunPlanner` keeps the compaction decisions behind the last committed plan
  and replays them before the budget check on every later plan: identical
  replacement content for fragments whose original content is unchanged and
  still optional. The uncompacted history is never judged again, so a scale
  measured on compacted content is never applied to uncompacted content. A
  fresh structural compaction runs on top only when the replayed set exceeds
  the budget. Replay that fails compaction validation falls back to today's
  fresh compaction. Replayed decisions emit no `context_compacted` event.

## Impact

- Affected spec: `context-management`.
- Affected code: `agent-runtime-context` (`compaction.rs`, `fragment.rs`),
  `agent-runtime` (`agent/planning.rs`, `agent/driver/provider.rs`,
  `harness/todos.rs`).
- No checkpoint or wire revision changes. Calibration and compaction memo are
  session-memory state. A resumed session starts uncalibrated with no memo,
  so its first compaction is fresh.
- On Anthropic, the adapter folds every system-role message into the
  top-level `system` field. A carried plan sends nothing extra there; only the
  tail fallback is hoisted ahead of history. Emitting mid-conversation system
  messages there is a separate change.
- Turn-end reconciliation (unfinished items cancelled, revision bumped) leaves
  no `write_todos` result to carry the new revision, so later turns send the
  tail fallback until the model writes the plan again. That multi-turn case is
  unmeasured.
