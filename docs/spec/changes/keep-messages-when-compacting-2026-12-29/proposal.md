---
created_at: 2026-12-29T05:46:50Z
updated_at: 2026-12-29T05:46:50Z
---

# Proposal: Keep messages when compacting

Status: approved by the owner on 2026-12-28 ("we do need to test out compact well").

## Why

In a session of 22 long user messages, each holding one decision, the model could
recall 9 after compaction. The other 13 were gone, including the two newest. No
summary had run.

- Structural compaction starts at the high watermark and works down to the low
  one. When tool results do not free enough, it cuts the largest history
  messages to 200 characters, the user's and the newest included.
- That drops usage far below the point where the semantic summary starts, so the
  summary never runs. In a month of real sessions all 16 compactions were cuts.

## What Changes

- Between the high watermark and the hard input budget, only reasoning, optional
  non-conversation content and tool results are reclaimed. Messages stay whole,
  so usage can reach the summary trigger.
- Only a request that would exceed the hard budget shortens messages: assistant
  messages before user messages, oldest first, the newest turns last.
- A shortened message keeps its beginning and end within a bound the policy sets
  for each role, far above 200 characters.

## Not Included

- Summarizing in the middle of a turn.
- Another trigger share or another default watermark.
