---
created_at: 2026-12-28T23:47:39Z
updated_at: 2026-12-28T23:47:39Z
completed_at:
---

# Tasks: Load tools and skills without rewriting the request

- [ ] Declare the loading mode on the provider; Chat Completions uses in place.
- [ ] Fix the tool list and system prompt at the first request, and keep them
      across turns and session resume.
- [ ] Return schemas and skill instructions in the result of the loading call.
- [ ] Add `registry.call` and unwrap it for policy, approval, events and records.
- [ ] Return the schema from `registry.search` for an exact or single match.
- [ ] Fold loaded abilities into their normal place when the request is rebuilt.
- [ ] Test every scenario, including resume and recovery after a crash.
- [ ] Verify formatting, Clippy and all tests.
- [ ] Measure the loads live, and compare failed tool calls over 20 runs.
