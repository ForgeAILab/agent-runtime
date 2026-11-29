# Tasks

## 1. Todo plan placement
- [x] 1.1 Contribute `harness:todo-plan` as `Continuation` in `ContextLane::TailContext`.
- [x] 1.2 Test that a revision leaves the history prefix of the rendered request unchanged.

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
- [x] 4.3 Short luna canaries instead of a full prog-bench rerun (owner's call): span-selector 76.5% -> 92.7% cache hit, 0/2 misses after `write_todos`; file-suffix under a 64K cap 59 -> 1 compactions, 55 -> 5 full misses, 56.5% -> 88.8% hit.
