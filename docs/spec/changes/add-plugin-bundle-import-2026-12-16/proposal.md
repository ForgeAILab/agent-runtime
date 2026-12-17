# Import agent plugin bundles

## Why

The approved OpenClaw-style compatibility layer lets an embedded Rust host and
a standalone file-based skills host share community instructions. A skill author
should be able to reuse an existing bundle without porting its plugin runtime.

## What

Add a leaf package with an offline inspector, a verified skill importer and a
reference CLI. Prioritize OpenClaw skills, Claude Code skills and commands, and
the common Codex and Agent Plugins layouts. Map MCP declarations for host review.

## Impact

No change to core or default runtime dependencies. No download, automatic
activation, hook execution, service startup, credential lookup or consumer
manifest change. Native plugin APIs and registries remain separate work.
