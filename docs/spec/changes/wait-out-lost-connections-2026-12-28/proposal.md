---
created_at: 2026-12-29T01:51:24Z
updated_at: 2026-12-29T03:23:05Z
---

# Proposal: Wait out a lost connection

Status: requested by the owner on 2026-12-28 as part of work on stability.

## Why

A request is retried a fixed number of times, at most 30 seconds apart. When the
network is down for longer than that, the turn ends and unattended work stops. On
2026-12-28 an outage ended a 20-minute headless run that could have continued.

## What Changes

- `RetryPolicy` gains `offline_wait_ms`. After the ordinary attempts are used up,
  a request that could not reach the endpoint keeps being retried, backing off to
  one minute, until that much time has passed since its first failure.
- The default is zero, so hosts that do not set it behave as before.

## Not Included

- Errors the endpoint itself returns, such as rate limits and server errors.
- Restarting a response that had already produced output.
