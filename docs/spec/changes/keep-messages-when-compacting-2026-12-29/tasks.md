---
created_at: 2026-12-29T05:46:50Z
updated_at: 2026-12-29T05:46:50Z
completed_at:
---

## 1. Implementation

- [x] 1.1 Reclaim non-message content first, and stop there when the request fits
- [x] 1.2 Shorten messages by role and age when the hard budget is exceeded
- [x] 1.3 Keep the beginning and end, with a bound for each role in the policy
- [x] 1.4 Replay earlier compactions unchanged, also those of older sessions
- [x] 1.5 Measure context pressure by the planner's count when it is higher

## 2. Checks

- [x] 2.1 Tests for every scenario, workspace tests, Clippy, rustfmt
- [ ] 2.2 Repeat the 22-message session in Smith
