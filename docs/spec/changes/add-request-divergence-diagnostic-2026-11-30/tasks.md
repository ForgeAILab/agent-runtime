---
created_at: 2026-11-30T09:37:03Z
updated_at: 2026-11-30T09:37:03Z
completed_at:
---

# Tasks

## 1. Request divergence diagnostic
- [ ] 1.1 Add the divergence type (change kind, shared-prefix segments and tokens, predecessor segment count, and per side of the break an optional fragment kind and optional safe fragment ID) and a pure function computing it from two ordered segment lists. Unit tests: appended, changed, removed, inserted, moved, empty predecessor.
- [ ] 1.2 Add optional `request_divergence` to `RuntimeEvent::CachePlanChanged` (serde default, skipped when absent). Update the event schema conformance in the testkit.
- [ ] 1.3 Compute it at both `CachePlanChanged` emission sites against the last provider-committed plan, or the restored previous cache plan after a resume. Keep it out of fingerprints, cache identity, persisted state, and checkpoint revisions.

## 2. Append-only regression test
- [ ] 2.1 Fake-provider session test: several tool-loop requests with `write_todos` revisions and a large tool output; assert every request reports `appended` except the expected breaks, and that those breaks name the right fragment kind.
- [ ] 2.2 Same session under a cap that forces one compaction: assert one `changed` divergence at the bounded tool result, then `appended` again on the following requests (memo replay).

## 3. Compaction rescue target
- [ ] 3.1 `compact_for_budget`: conversation-group eviction targets the compaction target instead of `input_budget`.
- [ ] 3.2 Unit test: with every tool result already bounded, the rescue reaches the low watermark, and a following small append does not compact again.

## 4. Verification
- [ ] 4.1 `cargo test` for the touched crates; clippy with `-D warnings`.
- [ ] 4.2 Smith build against the local runtime; Smith fixture regeneration for the new event field; Smith tests.
- [ ] 4.3 Short luna canary with `attribute.py`: the diagnostic's breaks match the provider-observed misses.
