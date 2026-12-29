---
created_at: 2026-12-29T08:57:15Z
updated_at: 2026-12-29T09:47:03Z
---

# Proposal: Carry sound

Approved by the owner on 2026-12-29.

## Why

Audio-capable models cannot hear user or tool clips; MCP discards them.

## What Changes

Carry audio like images, budget and window it before dispatch, and send it
on Responses. Use readable placeholders elsewhere.

## Impact

Breaking for exhaustive `ContentPart` matches. Existing journals and both
checkpoint revisions stay valid.
