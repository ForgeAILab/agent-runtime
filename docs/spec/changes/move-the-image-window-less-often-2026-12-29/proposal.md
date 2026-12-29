---
created_at: 2026-12-29T11:11:05Z
updated_at: 2026-12-29T11:53:32Z
---

# Proposal: Move the image window less often

Approved by the owner on 2026-12-29.

## Why

Moving every ten images invalidated early messages and accounted for 59% of
new input tokens on a measured day of visual work.

## What Changes

Let hosts set a higher image count before cutting back to `inline`, or trigger
that same cut earlier by encoded URL bytes. Replay moves from history alone.

## Impact

Unreleased. Rust `ImageWindow` literals need two optional fields. Unset fields
preserve old policies and plan revisions. No journal or checkpoint changes.
