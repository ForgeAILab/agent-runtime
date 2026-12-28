# Import community skills

Use `agent-plugins` to inspect a **local directory**, review a skill's instructions
and install a copy into a file-based agent host. Nothing is enabled by the
importer. Use a stable, unpacked source and a destination you control.

## Try the example

From the workspace root, build the CLI and inspect the [handoff bundle](../crates/agent-runtime-plugins/examples/handoff).
It includes a skill with OpenClaw requirements and a Claude Code command.

```sh
cargo build --locked -p agent-runtime-plugins
bundle=crates/agent-runtime-plugins/examples/handoff
target/debug/agent-plugins inspect "$bundle"
target/debug/agent-plugins review "$bundle" project-handoff
```

The review prints the normalized Markdown, supporting text, warnings and
`skill.sha256`. Review all of it. The instructions will be available to a
model once you enable the skill. Treat them as untrusted content.
To install the reviewed snapshot in a fresh directory, paste that digest
in place of `REVIEWED_SHA256`.

```sh
skills_dir=$(mktemp -d)
target/debug/agent-plugins install "$bundle" project-handoff REVIEWED_SHA256 "$skills_dir"
printf '%s\n' "$skills_dir"
```

For Volnor, choose a persistent directory outside the app home instead of
the temporary directory above. Add it under **Permissions → Skills**, then
enable the skill. You can also use the existing `skills` directory inside
the app home. Volnor separately pins the installed `SKILL.md`. Its digest
covers that file alone, so it differs from the import digest. Other hosts
may automatically activate files dropped into their search paths.

Replace `"$bundle"` with one unpacked skill, a directory containing skill
folders, or a single plugin directory. For a marketplace checkout, select
the desired plugin subdirectory. For a standalone OpenClaw example, inspect
`"$bundle/skills/project-handoff"`. For the Claude command, review
`resume-work` and install it using its own digest.

## Compatibility

| Input | What is recognized |
| --- | --- |
| [OpenClaw skills](https://docs.openclaw.ai/tools/skills) | Standalone or unpacked ClawHub skills, default `skills/`, and relative skill roots in `openclaw.plugin.json`. The report exposes bins, alternatives, environment names, config keys, operating systems, primary environment variable and `always`. |
| [Claude Code](https://code.claude.com/docs/en/plugins/manifest-reference) | `.claude-plugin/plugin.json`, conventional skill folders, additional skill roots, Markdown commands and inline or file-based MCP maps. Manifestless conventional folders also work. |
| [Codex](https://developers.openai.com/plugins/build/plugins) | `.codex-plugin/plugin.json`, skill roots and `.mcp.json` or declared MCP maps. |
| [Agent Plugins](https://agent-plugins.org/specification) | Root `plugin.json` with a 1.0.0 or 1.1.0 schema, `skills/*/SKILL.md` and matching `mcp.json`. This is a subset reader, without full schema validation. |

For mixed layouts, the portable manifest takes precedence, followed by
Claude, Codex and OpenClaw. A declared skill name takes precedence over its
source folder. For inferred names, uppercase ASCII letters become lowercase
and underscores become hyphens. Names must contain 1–64 lowercase ASCII letters, digits or
hyphens, with no leading or trailing hyphen. When two candidates claim the
same name, both are skipped. Use the source skill's own directory to choose
one deliberately. A manual-only command or skill declaring
`disable-model-invocation: true` is skipped to preserve its restriction.

The installed file contains a normalized name and description followed by
the original Markdown body. Review any unresolved command arguments or host
path placeholders. The CLI copies referenced sibling Markdown guides and
direct `.md`, `.txt`, `.json` and `.csv` documents under `references/`.
Other directories, executables, assets, hooks, installer instructions,
native plugin registrations, host settings and automatic tool permissions
are excluded. The importer does not interpret shell syntax. Choose an
instruction-only host that likewise treats these bodies as text.

MCP servers are **review only**. The report lists names and recognized
transports. Configurations are never written, interpolated, connected or
started. The library provides the original untrusted object via
`Server::untrusted_config()` for a host with its own validation, authentication
and consent flow. That object can contain secrets. Review data omits the
object, but author-written text and filenames are still untrusted.

## Rust hosts

```rust
use agent_runtime_plugins::{inspect, Error};
use std::path::Path;

fn install(source: &Path, destination: &Path, name: &str, approved: &str)
    -> Result<agent_runtime_ability::Skill, Error>
{
    let bundle = inspect(source)?;
    bundle.skill(name)?.install(destination, approved)
}
```

Before that call, present `Candidate::info()`, `markdown()` and
`references()` and check the requirements against the intended runtime.
Store the digest approved by the user. A fresh scan rejects a stale digest.
An in-memory candidate always uses its original bytes. The returned skill
uses the host registry layer and verifies the installed instructions when
loaded. The host must handle eligibility, registration and any subsequent
changes to supporting files.

## Limits and failure handling

- Per inspection, 4,096 enumerated directory entries, 256 instruction
  candidates, 128 MCP declarations and 8 MiB of file content.
- Per document, 16 KiB of YAML frontmatter, 64 KiB of Markdown body and
  1,024 characters of normalized description. Up to 32 supporting files per
  skill. JSON manifests and individual supporting documents are capped at
  256 KiB each.
- The inspector checks paths under the source root and rejects parent
  traversal, symlinks and special files it would read. Keep the tree stable
  during inspection. These checks do not isolate concurrent filesystem
  mutations by another process.
- Installation creates a new directory and refuses existing destinations.
  Updates require a fresh review and a free destination. No Git fetches,
  archive extraction, package installs or automatic updates are performed.

Run `cargo test --locked -p agent-runtime-plugins` for the offline suite.
