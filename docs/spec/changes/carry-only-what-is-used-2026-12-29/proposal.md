---
created_at: 2026-12-29T12:23:03Z
updated_at: 2026-12-29T13:11:09Z
---

# Carry only what is used

## Why

Flat-summary hosts build the LCM coordinator. Embedders can also get two SHA-2
stacks, and this workspace maintains two unused host packages.

## What

Make LCM opt-in, preserve saved data and hashes, use sha2 0.11 and retire the
example CLI and observability sinks. Keep the CLI agent adapters.

## Impact

Breaking in unreleased 0.19.0: LCM hosts opt in, hosts supply their own event
sinks and executable. Support Rust 1.88. Owner approved 2026-12-29.
