---
created_at: 2026-12-08T05:39:48Z
updated_at: 2026-12-08T05:39:48Z
---

# Add model discovery

## Why

Xinju and Volnor need to let an owner pick a provider, enter a key, and choose
a model with its token limits and reasoning support already filled in.

## What Changes

- Publish a trusted vendor table and use it as the source of preset URLs.
- List validated models from the cached models.dev catalog.
- Discover models on demand through an origin-bound provider transport.
- Enrich discovered models with catalog facts, and resolve selected models
  using the existing layered profile resolver.

## Impact

The change adds APIs to `agent-runtime-provider` and adds requirements to
`model-catalog` and `provider-runtime`.

The owner approved implementation and release in v0.16.0 on 2026-12-08.
