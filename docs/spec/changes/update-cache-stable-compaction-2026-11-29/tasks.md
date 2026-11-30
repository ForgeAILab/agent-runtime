# Tasks

## 1. Todo plan placement
- [x] 1.1 Contribute `harness:todo-plan` as `Continuation` in `ContextLane::TailContext`.
- [x] 1.2 Test that a revision leaves the history prefix of the rendered request unchanged.
- [x] 1.3 Carry the plan by its `write_todos` result: `ContextFragment::carried_by`, an omit-and-pin pass in `RunPlanner`, the contributor names its carrier; the tail placement remains as the fallback. Tests: carried plan omitted with its carrier kept from compaction (fails without the pin), changed carrier falls back to the tail.

- [x] 1.4 Decide the carrier-less plan after turn-end reconciliation: it renders at the tail on every request of later turns until the next `write_todos`. Measure with a two-turn luna session, or change what a fully terminal plan renders.
  Measured 2026-11-30 (three-turn luna session, resumed between turns): reconciliation fires only when a turn ends with pending items (0 of 11 single-turn prog-bench sessions). The tail plan lasted one request, because the model rewrote the plan at once. Its cost was routing, not content: a changing system block with sealed history makes `cache_boundary` drop the request's cache identity, and Smith's ChatGPT adapter keyed `prompt_cache_key` by that identity, so the request went to another server (57K re-sent). Smith now keys by the session id. Kept as is; the Anthropic side of the boundary rule is a separate question.

## 2. Provider-calibrated estimates
- [x] 2.1 Add a bounded calibration scale to `RunPlanner` and a sizer wrapper that scales observed fragments during planning. Correction budgets keep the raw sizer.
- [x] 2.2 Observe provider-reported input after each attempt whose request matches its plan.
- [x] 2.3 Unit tests: calibration applies, small samples are ignored, bounds hold.

## 3. Compaction replay
- [x] 3.1 Add `CompactionMemo` (record/replay) to `agent-runtime-context`.
- [x] 3.2 Replay the memo in `RunPlanner` before the budget check; stage the new memo per plan and commit it with `commit_provider_plan`.
- [x] 3.3 Unit tests: replay keeps prior bounded content, still-over-budget compacts on top, invalid replay falls back.

## 4. Verification
- [x] 4.1 `cargo test` for `agent-runtime-context` and `agent-runtime`; clippy.
- [x] 4.2 Smith build against the local runtime; Smith runtime tests.
- [x] 4.3 Short luna canaries instead of a full prog-bench rerun (owner's call). Results in `/Volumes/Data/smith-harbor/reports/prog-bench-2026-11-29/canaries-cache-fix.md`. Under a 64K cap: compactions fell from 59 to 1, with no history evicted after the id-keying fix. The tail plan regressed partial reuse. The carried plan (5ca9634) reached a 95.1% hit rate with 0 of 52 requests lagging and 103K uncached, against 977K for the base binary.
