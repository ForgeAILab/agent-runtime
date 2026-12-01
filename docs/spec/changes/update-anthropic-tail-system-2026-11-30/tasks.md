---
created_at: 2026-12-01T04:44:46Z
updated_at: 2026-12-01T09:28:12Z
completed_at: 2026-12-01T08:15:15Z
---

## 1. Contract

- [x] 1.1 Add `TrailingSystemPlacement` and `ProviderCacheContract::trailing_system` (default `Hoisted`, skipped when default).
- [x] 1.2 Reconcile the field from the provider's declared contract in the runtime builder.

## 2. Planner

- [x] 2.1 Carry the placement into `ContextPlanner::plan` from `plan_with_cache_and_revisions`.
- [x] 2.2 With `InPlace`, keep the boundary exact for a changing system block that trails every non-system message after a user or tool-result message; never count it as stable.
- [x] 2.3 Unit tests: trailing note keeps history and rolling markers; a changing Memory-lane block bounds the prefix exactly as under `Hoisted`; changing instructions still zero the boundary; `Hoisted` behaves as before.

## 3. Anthropic adapter

- [x] 3.1 Declare `InPlace` in `normalize_cache_capabilities`.
- [x] 3.2 Render the closing system run in place: one `role: system` message on supporting models, `<system-reminder>` text blocks in the preceding user message otherwise, and a user message of `<system-reminder>` blocks after an assistant message.
- [x] 3.3 `AnthropicConfig::mid_conversation_system` override and model-id inference.
- [x] 3.4 Markers never land on the note; system-lane marker accounting counts only hoisted blocks.
- [x] 3.5 Unit tests for both wire forms, hoisting fallback, markers, and the declared contract (the planner side is covered by 2.3 and the builder reconciliation test).

- [x] 3.6 Responses and Chat Completions declare `InPlace`.

## 4. Goal harness

- [x] 4.1 Split the goal context into a stable Memory-lane fragment and a TailContext usage fragment.
- [x] 4.2 Update goal tests and the goal conformance expectations.

## 5. Verification

- [x] 5.1 Workspace tests and clippy (2,449 passed, clippy clean).
- [x] 5.2 Three-turn Opus 5.5 canary before and after (64K cap): unmarked requests 7 → 0, uncached 338K → 2K, cache read 76.8% → 95.9%, $2.55 → $1.06 (2026-12-01).
