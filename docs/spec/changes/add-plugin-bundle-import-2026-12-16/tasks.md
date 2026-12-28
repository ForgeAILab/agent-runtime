## Import agent bundles

- [x] 1. Add package, bounded metadata parsing and OpenClaw requirements.
- [x] 2. Implement local layout discovery, diagnostics and inert MCP mapping.
- [x] 3. Materialize reviewed skills and expose inspection and import in the CLI.
- [x] 4. Test external formats, boundary failures, activation and a file host. Document usage.

## Verification

- The 17 offline tests pass on Rust 1.86.0 and stable. Workspace formatting
  and Clippy with all targets and features pass.
- All-feature workspace coverage across two runs totals 2,553 passed and 11
  ignored. The 64 session journal equivalence tests passed in the 305-test
  integration run. The final run filtered out that group and passed 2,489 tests.
- On 2026-12-16, inspection accepted 40 of 40 sampled OpenClaw skill files
  and 69 of 70 Claude and Codex skill files. One description exceeded the
  1,024-character limit. Inspection found server declarations in 52 of 52
  sampled Claude and Codex manifest and MCP file pairs. These are parsing
  checks only. No third-party code was run or server contacted.
- Volnor 0.1.0 in a temporary home discovered both demo instructions as new
  skills. Enabling one succeeded. Editing it changed its state to changed.
- Cargo Deny reports 11 existing advisory failures, down from 14 on the
  parent revision after the serde_json patch. Bans, licenses and sources pass.
