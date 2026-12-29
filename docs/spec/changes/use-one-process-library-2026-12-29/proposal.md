---
created_at: 2026-12-29T17:58:31Z
updated_at: 2026-12-29T18:34:23Z
---

# Use one process library

## Why

The command provider brings in command-group and nix 0.27. CLI agents manage
Unix groups separately, and the locked MCP transport uses process-wrap 9.

## What

Use process-wrap 10 for child processes, keeping command hosting optional and
cleanup tied to the lifetime of the whole group, not just its leader.

## Impact

No public API change. Prepare 0.19.0 separately. Owner approved 2026-12-29.
