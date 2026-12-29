---
created_at: 2026-12-29T08:57:15Z
updated_at: 2026-12-29T09:47:02Z
---

# Proposal: Fall back on rejected credentials

Approved by the owner on 2026-12-29.

## Why

A credential rejection ends a turn even with a usable backup.

## What Changes

After the existing renewal opportunity, advance safely past routes sharing
that credential and report `credential_rejected`.

## Impact

Breaking for exhaustive matches on `ModelFallbackReason`. No new retries.
