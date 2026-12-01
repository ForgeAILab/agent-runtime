---
created_at: 2026-12-01T07:01:57Z
updated_at: 2026-12-01T09:28:13Z
completed_at: 2026-12-01T09:28:13Z
---

## 1. Context planner

- [x] 1.1 Under `InPlace`, treat every system fragment after the first non-system message as in place; fail closed when a stable in-place note has no stable message after it.
- [x] 1.2 Export the closing-note run of a fragment set for the runtime planner.
- [x] 1.3 Unit tests: a sealed note before its response keeps the boundary; mid-history notes are not system blocks; `Hoisted` unchanged.

## 2. Runtime ledger

- [x] 2.1 Stage closing notes with the plan; on provider commit make them pending at the response position.
- [x] 2.2 Settle pending notes once history holds an assistant message there; drop entries whose response is gone or changed.
- [x] 2.3 Render settled notes before their response with its group and cache class; carry an unchanged closing note by its latest copy.
- [x] 2.4 Persist and restore the ledger in `runtime.core.sent_notes` as redaction-safe state; keep only all-`Public` closing runs; discard an unreadable record.
- [x] 2.5 Unit tests: a note stays in place across requests; an unchanged note is not repeated; a changed one is appended; a failed attempt records nothing; a run with a sensitive note is not kept; resume restores.
- [x] 2.6 Integration test: save through a store that drops non-redaction-safe state and round-trips JSON, resume in a new runtime, and the next request extends the last one (fails with a sensitive record).

## 3. Anthropic adapter

- [x] 3.1 Render mid-history system runs in place (system message, appended reminder, or user reminder) and map markers by canonical position.
- [x] 3.2 Unit tests: identical bytes for a note when closing and when in history; markers skip system messages; reminder forms.
- [x] 3.3 Responses, Chat Completions and Smith's ChatGPT adapter render a kept note at the same position and bytes (wire tests); `TrailingSystemPlacement::InPlace` documents the wider contract.

## 4. Verification

- [x] 4.1 Workspace tests and clippy (2,462 passed, clippy clean).
- [x] 4.2 Live probe (Opus 5.5, 2026-12-01): a thinking block produced after a note kept in place replays with no `input_transformations` for the system-message, appended-reminder and continuation forms; a moved note gave 400 / `thinking_dropped`.
- [x] 4.3 Three-turn Opus 5.5 canary: no `removed … sent-note` divergence and a cache read on the first request after each resume (rerun 2026-12-01: 2K uncached, 96.2% read, $0.98; turn 3 resumed reading 49.3K with `sent-note:23:0000` in place; the budget notice did not fire).
