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

- Structural compaction starts when a request exceeds the input budget and works
  down to the low watermark. When tool results do not free enough for that, it
  cuts the largest history messages to 200 characters, the user's and the newest
  included, although the request may already fit.
- That drops usage far below the point where the semantic summary starts, so the
  summary never runs. In a month of real sessions all 16 compactions were cuts.

## What Changes

- Nothing is cut while a request fits the hard input budget, as today.
- Reasoning, optional non-conversation content and tool results are reclaimed
  first, down to the low watermark. When the request fits after that, messages
  stay whole, so usage can reach the summary trigger.
- Only a request that still does not fit shortens messages: assistant
  messages before user messages, oldest first, the newest turns last.
- A shortened message keeps its beginning and end within a bound the policy sets
  for each role, far above 200 characters.

- The summary trigger uses the planner's count of the last request when it is higher
  than the provider's. In the test the planner called a 26,000-token window full at
  25,996, where the provider counted 20,696, so the summary still came too late.

## Not Included

- Summarizing in the middle of a turn.
- Another trigger share or another default watermark.
