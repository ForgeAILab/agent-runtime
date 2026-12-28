---
created_at: 2026-12-28T23:11:32Z
updated_at: 2026-12-28T23:11:32Z
---

# Proposal: Send a model its earlier reasoning back

Status: approved by the owner on 2026-12-28.

## Why

The runtime dropped unsigned reasoning from every turn but the active one. That
rewrote history at each new turn, so the provider's cache missed from the last
turn's first response on. On GLM-5.3, about 9,500 of 14,000 tokens were sent
again for each new message, in 3 of 3 runs. With this change it is 34 to 60.

Endpoints also document the opposite rule. Z.AI's Coding Plan and Kimi's coding
models keep earlier `reasoning_content`, and DeepSeek returns an error when it is
missing from a request with tools.

## What Changes

- The Chat Completions adapter returns the model's own `reasoning_content` from
  earlier turns by default. `OpenAiConfig::without_prior_reasoning` turns it off.
- Reasoning from another model, or of unknown origin, is still omitted.
- Compaction may still remove earlier reasoning when context runs short.

## Impact

- **BREAKING:** `Message::for_reasoning_replay` and `OpenAiConfig`.
- Requests to these endpoints carry more input, nearly all of it cached.
