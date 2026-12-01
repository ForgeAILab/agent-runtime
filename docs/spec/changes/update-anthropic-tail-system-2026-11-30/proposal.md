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

Preserved thinking binds each thinking block to `system`, the tools, and every
message before it; this account enforces the check (a mismatched replay returns
400 unless `drop_block` is set, probed 2026-12-01). A hoisted note that changes
or appears invalidates every thinking block in the conversation. A note at the
tail that moves on the next request invalidates the block produced after it
instead (see Not in scope).

A goal continuation turn has no new user message: its request ends with the
previous turn's assistant message, and the internal-turn note is hoisted. Opus
5.5 rejects that request ("This model does not support assistant message
prefill", probed 2026-12-01), as do the other models that dropped prefill.

## What Changes

- **Core:** `ProviderCacheContract` gains `trailing_system`
  (`TrailingSystemPlacement::Hoisted` by default, or `InPlace`). An adapter
  declares `InPlace` when it renders the system messages that close the
  request after the conversation instead of hoisting them. Runtime
  reconciliation takes this field from the provider's declaration.
- **Planner:** with `InPlace`, a changing system block that trails every
  non-system message no longer makes the boundary inexact. Changing
  instruction blocks and system blocks elsewhere keep the current rule.
- **Anthropic adapter:** declares `InPlace` and renders the closing system run
  in place, merged into one message. After a user or tool-result message it is
  a `{"role": "system"}` message on models that accept mid-conversation system
  messages, otherwise `<system-reminder>` text blocks appended to that user
  message. After an assistant message it is a user message of
  `<system-reminder>` blocks, so the first request of a goal continuation turn
  is no longer rejected as a prefill. Its later requests still replay a
  thinking block produced after the moved note (dropped under `drop_block`,
  400 otherwise).
  `AnthropicConfig::mid_conversation_system` overrides the model-id inference.
  Cache markers never land on the note.
- **Responses and Chat Completions adapters:** already render every system
  message where it stands; they now declare `InPlace`. Gemini keeps `Hoisted`.
- **Goal harness:** the goal context splits in two. The Memory-lane fragment
  keeps identity, objective, status, budget, stopped reason and tool policy,
  is cache-stable and changes only when the goal does. Usage, remaining budget
  and `updated_at` move to a `TailContext` fragment.

## Impact

- Affected specs: context-management, provider-runtime, goal-harness
- Affected code: `agent-runtime-core/src/provider.rs`,
  `agent-runtime-context/src/planner.rs`, `agent-runtime/src/runtime/builder.rs`,
  `agent-runtime-provider/src/{anthropic,responses,openai}.rs`,
  `agent-runtime/src/harness/goals.rs`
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
  the transcript and is proposed separately. Trade-off: while a constant note
  lasts several requests, today's hoisting keeps that stretch's thinking valid
  (and drops the thinking from before the note), while this change keeps the
  earlier thinking and drops the stretch's. Derived from the documented check;
  the adapter does not read `input_transformations`, so it is not measured.
- Gemini keeps `Hoisted`: it folds system messages into `system_instruction`.
