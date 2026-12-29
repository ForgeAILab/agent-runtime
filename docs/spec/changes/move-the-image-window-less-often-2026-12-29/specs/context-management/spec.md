## MODIFIED Requirements

### Requirement: Image parts are projected per request

Before sizing and cache identity, the planner SHALL replace omitted images
with `[image <id>: <mime>[ <w>×<h>] not included in this request]` without
changing history. The ID is the first eight lowercase SHA-256 hex digits of
the URL; include dimensions for readable PNG, JPEG, GIF and WebP headers.
Report text-only and window replacements separately.

Text-only profiles SHALL omit every image. Image profiles without a window
SHALL keep all images. With a window, keep the newest end-user message exempt
from both marks. Replay other images, including nested tool results, in order.
On reaching `high` images or `max_bytes` UTF-8 bytes of retained encoded URLs
(including headers, without fetching), the planner SHALL keep the newest
`inline` images, or all if fewer. Count those survivors toward the next move.
Clamp `inline` to at least one and `high` to at least `inline + 1`.

Plan input revisions MUST reflect configured marks. Absent marks mean twice
`inline` and no byte trigger, with unchanged serialization and revisions.
Old policies and journals SHALL load without a checkpoint revision change.

#### Scenario: Stable prefix after a move

- **GIVEN** `inline = 2`, `high = 7` and seven counted images
- **WHEN** images eight through eleven arrive, including after rebuild, retry or resume
- **THEN** the first five remain placeholders and all later images stay inline
- **AND** image twelve triggers a single cut back to two

#### Scenario: Earlier byte move

- **WHEN** five ten-byte URLs reach `max_bytes = 50` before `high = 7`
- **THEN** with `inline = 2` the last two remain, contributing twenty bytes

#### Scenario: Legacy window

- **WHEN** a policy specifying only `inline = 10` projects twenty counted images
- **THEN** ten stay inline, in addition to every image of the newest user message
