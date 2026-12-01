---
created_at: 2026-12-01T04:44:46Z
updated_at: 2026-12-01T04:44:46Z
---

# Keep Anthropic cache markers when a system note trails the conversation

## Why

The Anthropic adapter moves every system message into the top-level `system`
field, which goes on the wire before all messages. A `TailContext` note (the
low-budget notice, a todo plan that is not carried, internal-turn input)
therefore sits ahead of the whole history on Anthropic, not after it. The
planner knows this: a changing system block plus any stable history message
zeroes the provider cache boundary, so from the second turn on such a request
carries no `cache_control` at all and reads and writes nothing, tools and the
system prompt included. In the first turn the note still sits in `system`, so
the history marker reads only while the note's text is unchanged.

The goal block (`harness:persistent-goal`) has the same problem from the
Memory lane: it carries usage and `updated_at`, so it changes on every request
and rewrites the prompt ahead of all history, on Anthropic and on ChatGPT.

Moving changing content out of `system` also helps preserved thinking: a
changed `system` invalidates every thinking block in the conversation, while a
note at the tail affects only reasoning produced after it.

## What Changes

- **Core:** `ProviderCacheContract` gains `trailing_system`
  (`TrailingSystemPlacement::Hoisted` by default, or `InPlace`). An adapter
  declares `InPlace` when it renders system messages that trail the
  conversation after the last user or tool-result message instead of hoisting
  them. Runtime reconciliation takes this field from the provider's declaration.
- **Planner:** with `InPlace`, a changing system block that trails every
  non-system message, and follows a user or tool-result message, no longer
  makes the boundary inexact. Changing instruction blocks and system blocks
  elsewhere keep the current rule.
- **Anthropic adapter:** declares `InPlace` and renders the trailing system
  run in place, merged into one message: a `{"role": "system"}` message on
  models that accept mid-conversation system messages, otherwise text blocks
  wrapped in `<system-reminder>` appended to the preceding user message.
  `AnthropicConfig::mid_conversation_system` overrides the model-id inference.
  Cache markers never land on the note.
- **Goal harness:** the goal context splits in two. The Memory-lane fragment
  keeps identity, objective, status, budget, stopped reason and tool policy,
  is cache-stable and changes only when the goal does. Usage, remaining budget
  and `updated_at` move to a `TailContext` fragment.

## Impact

- Affected specs: context-management, provider-runtime, goal-harness
- Affected code: `agent-runtime-core/src/provider.rs`,
  `agent-runtime-context/src/planner.rs`, `agent-runtime/src/runtime/builder.rs`,
  `agent-runtime-provider/src/anthropic.rs`, `agent-runtime/src/harness/goals.rs`
- **Breaking:** `ProviderCacheContract` gains a public field, so struct
  literals without `..Default::default()` stop compiling. Released as 0.15.0.
- Wire: Anthropic requests with a trailing system note change shape (the note
  leaves `system`). Sessions in flight take one cache miss on upgrade.
- Checkpoints: no revision constant changes; the new field is skipped when it
  has its default value.

## Not in scope

- Keeping a sent note in place on later requests (append-only notes). A note
  that moves to the new tail on each request still invalidates the thinking
  produced after it on preserved-thinking models; that needs notes recorded in
  the transcript and is proposed separately.
- Other adapters keep `Hoisted`.
