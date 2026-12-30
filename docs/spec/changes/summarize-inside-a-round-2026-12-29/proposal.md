---
created_at: 2026-12-29T23:40:03Z
updated_at: 2026-12-30T00:29:23Z
---

# Summarize inside a round

## Why
A single tool-heavy round can overflow several windows before four user turns exist.

## What
Replace turn floors with token budgets and checkpoint flat summaries at complete exchanges. Support fresh attachments and host-requested compaction. Allow writer changes, bounded retries and reuse of verified append-only prefixes.

## Impact
Breaking flat API in 0.20.0. Preserve old summaries, checkpoint revisions, structural fallback and LCM hosts. Owner approved 2026-12-29.
