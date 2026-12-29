---
created_at: 2026-12-28T23:47:39Z
updated_at: 2026-12-29T01:22:37Z
---

# Proposal: Load tools and skills without rewriting the request

Status: approved by the owner on 2026-12-28.

## Why

Loading a tool adds its schema to `tools`, and loading a skill adds its
instructions to the system prompt. Both come before the conversation. In a
14K-token GLM-5.3 session on 2026-12-28, loading one tool sent about 9,600 tokens
again (3 of 3 runs) and one skill about 10,900 (1 run). The cost grows with the
conversation. The ChatGPT endpoint reports 60 to 180 new tokens for the same loads.

## What Changes

- A provider declares how it takes abilities loaded mid-session. The Chat
  Completions adapter declares **in place**; every other adapter keeps today's
  behavior.
- In place, the first request fixes `tools` and the system prompt. A later load
  returns the tool's description and schema, or the skill's instructions, as the
  result of the call that loaded it.
- The model calls such a tool through `registry.call`, which is always in
  `tools`. The runtime unwraps it, so policy, approval, hooks, events, limits
  and records see the real tool.
- `registry.search` with an exact name or a single match also returns the schema,
  so the model can call the tool without a separate activation.
- When the request is rebuilt anyway, by compaction or a model change, loaded
  tools and skills move to their normal place.

## Out of Scope

- Anthropic's `tool_addition` blocks, which follow as a separate change.
- Which abilities load at the start of a session.

## Result

Measured on 2026-12-28 with GLM-5.3. Loading a tool sent 323 and 392 new tokens,
and a skill 1,687. Over 20 runs each of three tasks that need tools not loaded at
the start, on a quiet machine: 54 failed calls of 310 in place, against 55 of 329
with native tools, and every answer right in both. The failures were web fetches
of one host that did not resolve and shell commands; none was a malformed
`registry.call`. An earlier pass during a full build had 32 of 251 against 23 of
213, with four native runs failing outright.

## Impact

- **BREAKING:** `registry.call` becomes a protected tool name.
- Affected code: live abilities, turn planning, tool preparation and recovery,
  the Chat Completions adapter.
