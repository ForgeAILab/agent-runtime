---
created_at: 2026-12-28T23:47:39Z
updated_at: 2026-12-29T01:22:37Z
completed_at: 2026-12-29T01:22:37Z
---

# Tasks: Load tools and skills without rewriting the request

- [x] Declare the loading mode on the provider; Chat Completions uses in place.
- [x] Fix the tool list and system prompt at the first request, and keep them
      across turns and session resume.
- [x] Return schemas and skill instructions in the result of the loading call.
- [x] Add `registry.call` and unwrap it for policy, approval, events and records.
- [x] Return the schema from `registry.search` for an exact or single match.
- [x] Fold loaded abilities into their normal place when the request is rebuilt.
- [x] Test every scenario, including resume and recovery after a crash.
- [x] Verify formatting, Clippy and all tests.
- [x] Measure the loads live, and compare failed tool calls over 20 runs.
