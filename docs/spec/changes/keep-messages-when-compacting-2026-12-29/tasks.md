---
created_at: 2026-12-29T05:46:50Z
updated_at: 2026-12-29T05:46:50Z
completed_at:
---

## 1. Implementation

- [ ] 1.1 Reclaim only non-message content between the high watermark and the hard budget
- [ ] 1.2 Shorten messages by role and age when the hard budget is exceeded
- [ ] 1.3 Keep the beginning and end, with a bound for each role in the policy
- [ ] 1.4 Replay earlier compactions unchanged, also those of older sessions

## 2. Checks

- [ ] 2.1 Tests for every scenario, workspace tests, Clippy, rustfmt
- [ ] 2.2 Repeat the 22-message session in Smith
