---
created_at: 2026-11-30T09:37:03Z
updated_at: 2026-11-30T10:18:45Z
completed_at:
---

# Tasks

## 1. Request divergence diagnostic
- [x] 1.1 Add the divergence type (change kind, shared-prefix segments and tokens, predecessor segment count, and per side of the break an optional fragment kind and optional safe fragment ID) and a pure function computing it from two ordered segment lists. Unit tests: appended, changed, removed, inserted, moved, empty predecessor.
- [x] 1.2 Add optional `request_divergence` to `RuntimeEvent::CachePlanChanged` (serde default, skipped when absent). Update the event schema conformance in the testkit.
- [x] 1.3 Compute it at both `CachePlanChanged` emission sites against the last provider-committed plan, or the restored previous cache plan after a resume. Keep it out of fingerprints, cache identity, persisted state, and checkpoint revisions.

## 2. Append-only regression test
- [ ] 2.1 Fake-provider session test: several tool-loop requests with `write_todos` revisions and a large tool output; assert every request reports `appended` except the expected breaks, and that those breaks name the right fragment kind.
- [ ] 2.2 Same session under a cap that forces one compaction: assert one `changed` divergence at the bounded tool result, then `appended` again on the following requests (memo replay).

## 3. Compaction rescue target
- [x] 3.1 `compact_for_budget`: conversation-group eviction targets the compaction target instead of `input_budget`.
- [x] 3.2 Unit test: with every tool result already bounded, the rescue reaches the low watermark, and a following small append does not compact again.

## 4. Verification
- [ ] 4.1 `cargo test` for the touched crates; clippy with `-D warnings`.
- [ ] 4.2 Smith build against the local runtime; Smith fixture regeneration for the new event field; Smith tests.
- [ ] 4.3 Short luna canary with `attribute.py`: the diagnostic's breaks match the provider-observed misses.

## Implementation findings

Tasks 2.1 and 2.2 remain unchecked: the real fake-provider loop exposes an
existing non-content change before the expected compaction break.
`RunPlanner::fragments` changes an exchange's conversation group when it ages
out of the two most recent exchanges. `ContextFragment::content_hash` includes
that group. Five tool steps therefore report history hash changes even without
compaction, and an earlier assistant-history change can precede the bounded
tool result. The integration tests verify those diagnostics rather than
altering fingerprints, which this change explicitly prohibits. Establishing
the strict append-only invariant requires a separately authorized identity
change.

The configured TMPDIR exists but sandbox file creation there is denied.
Verification uses this worktree's `target/runtime-tests` on the Data volume.

Task 4.1 remains unchecked because the full verification is not green:
`journal::engine::tests::pinned_writer_commits_write_no_pin_bytes_as_history_grows`
fails its post-release collection assertion at
`crates/agent-runtime-core/src/journal/engine/tests.rs:362`, including isolated
retries. No journal implementation or test changes are included.

Final verification: context/core/testkit 1,067 passed, 1 failed, 0 ignored;
runtime 673 passed, 0 failed, 0 ignored; workspace clippy with warnings denied
exited successfully. All nine added tests pass. Logs are retained under
`target/request-divergence-verification/`.
