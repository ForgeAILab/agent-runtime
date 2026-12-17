## ADDED Requirements

### Requirement: Local bundle discovery

An isolated library SHALL inspect local OpenClaw skills, Claude Code bundles
and standard Codex and Agent Plugins directories without executing code.
It MUST identify unsupported executable components and report malformed entries.

#### Scenario: Mixed package

- **WHEN** a Claude plugin includes commands, skills, hooks and MCP tools
- **THEN** skills and commands become instruction candidates, MCP entries are
  available for explicit review and no hooks or servers run.

### Requirement: Reviewed installation

The CLI MUST bind installation to reviewed content, reject escaping paths,
links, collisions and oversized input, and leave activation to the host.

#### Scenario: A source changes after inspection

- **WHEN** the installer sees a different revision from the one requested
- **THEN** it leaves the destination unchanged.

### Requirement: Host-neutral requirements

The library SHALL carry OpenClaw requirements and MCP descriptions as data.
The CLI MUST omit MCP credentials from its reports and errors.

#### Scenario: A skill needs environment variables

- **WHEN** a skill names a required credential
- **THEN** the inspector reports the variable name without looking up its value.
