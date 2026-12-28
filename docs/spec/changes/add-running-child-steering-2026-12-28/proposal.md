---
created_at: 2026-12-28T08:14:59Z
updated_at: 2026-12-28T08:14:59Z
---

# Proposal: Steer a running child

Status: approved by the owner on 2026-12-28.

## Why

A host can steer its own session's active turn, but not a child's. The
coordinator owns the child's session handle, and `follow_up` refuses a child
that is not idle. A parent that notices a child going the wrong way can only
wait for it or stop it. Codex and Claude Code both let a parent send a message
to a running agent.

## What Changes

- Add `DelegationCoordinator::steer`, which passes input to the running child's
  current turn through the existing `steer_current_turn` path and returns its
  receipt.
- Authorize it as its own delegation operation, `delegation.steer`.
- Return the input to the caller, with a reason, when the child cannot take it,
  so a host can choose `follow_up` instead.

## Impact

- Additive: no existing signature, event, or checkpoint format changes.
- Affected spec: `agent-delegation`. Affected code: `agent-runtime` delegation.
- Smith will use it to let `agent follow_up` reach a running child.
