---
created_at: 2026-12-29T03:59:24Z
updated_at: 2026-12-29T04:38:28Z
---

# Proposal: Deliver a child's result while the parent is working

Status: approved by the owner on 2026-12-28.

## Why

A finished child's result reaches the parent only when the parent's turn ends. In
a four-part investigation the children finished after 60 to 117 seconds, and the
parent, not knowing, worked on until 249 seconds and then checked their work
itself. One real job with six children took 47 minutes, most of it between turns.

## What Changes

- A host can let ready child outcomes join the parent's serving turn. The runtime
  adds them at the next boundary between tool results and the next model request.
- Each outcome is delivered once: into the turn, by a tool result, or by a
  child-completion turn. A crash neither loses nor repeats it.
- Without the setting, nothing changes.

## Not Included

- Interrupting a response that is being written.
- Extending a turn whose model has already given its final answer. A
  child-completion turn follows, as today.
