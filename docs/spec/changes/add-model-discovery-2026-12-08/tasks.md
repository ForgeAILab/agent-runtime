---
created_at: 2026-12-08T05:39:48Z
updated_at: 2026-12-08T05:39:48Z
completed_at:
---

## 1. Vendor presets

- [x] 1.1 Add vendor metadata and origin lookup, share URLs with all presets, and test consistency.

## 2. Cached catalog

- [x] 2.1 List validated cached records with display metadata and the declared input cap. Test cache policy, validation, and ordering.

## 3. Provider discovery

- [x] 3.1 Add bounded, origin-bound GET discovery for all four protocols and test requests, pagination, limits, and redaction.

## 4. Model selection

- [x] 4.1 Merge and sort choices with field provenance. Test discovered, empty, and catalog-only lists.
- [x] 4.2 Resolve a selected model with the layered resolver. Test cached metadata and explicit limits.

## 5. Release and verification

- [ ] 5.1 Prepare the workspace and changelog for v0.16.0.
- [ ] 5.2 Validate the change and run the available CI checks.
