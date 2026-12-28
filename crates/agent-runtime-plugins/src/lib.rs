//! Offline inspection of community bundles and reviewed import of instructions.
//! The host controls credentials, installation, eligibility and activation.
//! Inspect a stable, local directory. No plugin code is run.
#![forbid(unsafe_code)]

mod candidate;
mod frontmatter;
mod mcp;
mod source;

pub use candidate::{Candidate, SkillInfo};
pub use frontmatter::Requirements;
pub use mcp::{Server, Transport};
use serde::Serialize;
use serde_json::Value;
use source::{Source, local};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Failure to inspect or install. Parsing errors omit document values.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid input or a refused filesystem entry.
    #[error("{0}")]
    Invalid(&'static str),
    /// A scan exceeded a size or count bound.
    #[error("bundle limit exceeded")]
    Limit,
    /// The selected instructions differ from the reviewed revision.
    #[error("skill changed or digest is incorrect; inspect it again")]
    ReviewChanged,
    /// Installing over a directory or link is never implicit.
    #[error("a skill or file with this name already exists in the destination")]
    AlreadyInstalled,
    /// File access or creation failed.
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of bundle operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Layout used for discovery, independent of the skill's frontmatter.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    /// Single skill, unpacked collection, or conventional layout.
    Skills,
    /// OpenClaw plugin skill roots, standalone skill or ClawHub export.
    OpenClaw,
    /// Claude Code plugin.
    Claude,
    /// Codex plugin.
    Codex,
    /// Agent Plugins 1.0.0 or 1.1.0 directory.
    AgentPlugins,
}

/// Snapshot of available instructions and pending configuration.
#[derive(Debug, Serialize)]
pub struct Bundle {
    /// Detected format.
    pub format: Format,
    /// Candidates in name order. No automatic selection or installation.
    pub skills: Vec<Candidate>,
    /// Untrusted MCP server declarations, with credentials omitted from reports.
    pub servers: Vec<Server>,
    /// Unsupported components and invalid entries.
    pub warnings: Vec<String>,
}

impl Bundle {
    /// Look up one unambiguous skill by its normalized name.
    pub fn skill(&self, name: &str) -> Result<&Candidate> {
        self.skills
            .iter()
            .find(|s| s.info().name == name)
            .ok_or(Error::Invalid("no such importable skill"))
    }
}

fn many(v: &Value) -> &[Value] {
    match v {
        Value::Array(items) => items,
        _ => std::slice::from_ref(v),
    }
}

fn schema(value: &Value, kind: &str) -> Option<&'static str> {
    let id = value.get("$schema")?.as_str()?;
    ["1.0.0", "1.1.0"]
        .into_iter()
        .find(|v| id == format!("https://agent-plugins.org/schemas/{v}/{kind}.schema.json"))
}

fn matching_schema(manifest: &Value, mcp: &Value) -> bool {
    schema(manifest, "plugin").is_some_and(|v| schema(mcp, "mcp") == Some(v))
        && mcp.get("mcpServers").is_some_and(Value::is_object)
}

fn detect(src: &mut Source) -> Result<(Format, Value)> {
    for (path, format) in [
        ("plugin.json", Format::AgentPlugins),
        (".claude-plugin/plugin.json", Format::Claude),
        (".codex-plugin/plugin.json", Format::Codex),
        ("openclaw.plugin.json", Format::OpenClaw),
    ] {
        if src.kind(Path::new(path))?.is_none() {
            continue;
        }
        let manifest = src.json(Path::new(path))?;
        if format == Format::AgentPlugins && schema(&manifest, "plugin").is_none() {
            return Err(Error::Invalid("unrecognized portable plugin schema"));
        }
        return Ok((format, manifest));
    }
    let format = if src.kind(Path::new(".clawhub/origin.json"))?.is_some() {
        Format::OpenClaw
    } else {
        Format::Skills
    };
    Ok((format, Value::Null))
}

fn roots(
    declared: Option<&Value>,
    default: &str,
    include_default: bool,
) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    if include_default || declared.is_none() {
        paths.insert(PathBuf::from(default));
    }
    if let Some(items) = declared {
        for path in many(items) {
            let path = path
                .as_str()
                .ok_or(Error::Invalid("expected component path"))?;
            paths.insert(if matches!(path, "." | "./") {
                PathBuf::new()
            } else {
                local(path)?
            });
        }
    }
    Ok(paths)
}

fn discover(
    src: &mut Source,
    root: &Path,
    commands: bool,
    paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    if !root.as_os_str().is_empty() {
        let Some(kind) = src.kind(root)? else {
            return Ok(());
        };
        if kind.is_file() {
            if (commands && root.extension().is_some_and(|s| s == "md"))
                || (!commands && root.ends_with("SKILL.md"))
            {
                paths.insert(root.into());
                return Ok(());
            }
            return Err(Error::Invalid("unexpected component file"));
        }
    }
    if !commands && src.kind(&root.join("SKILL.md"))?.is_some() {
        paths.insert(root.join("SKILL.md"));
        return Ok(());
    }
    for entry in src.entries(root)? {
        let Some(kind) = src.kind(&entry)? else {
            continue;
        };
        if commands {
            if kind.is_file() && entry.extension().is_some_and(|s| s == "md") {
                paths.insert(entry);
            }
        } else if kind.is_dir() {
            let skill = entry.join("SKILL.md");
            if src.kind(&skill)?.is_some() {
                paths.insert(skill);
            }
        }
    }
    Ok(())
}

/// Inspect a local bundle, a skill folder or a directory of skills.
/// Never resolves remote sources, runs scripts, or connects to servers.
pub fn inspect(root: impl AsRef<Path>) -> Result<Bundle> {
    let mut src = Source::new(root.as_ref())?;
    let (mut format, manifest) = detect(&mut src)?;
    let portable = format == Format::AgentPlugins;
    let mut warnings = Vec::new();
    for (key, path) in [
        ("hooks", "hooks"),
        ("hooks", "hooks.json"),
        ("agents", "agents"),
        ("scripts", "scripts"),
        ("apps", ".app.json"),
        ("lspServers", ".lsp.json"),
        ("settings", "settings.json"),
    ] {
        if manifest.get(key).is_some() || src.kind(Path::new(path))?.is_some() {
            warnings.push(format!("ignored {key}"));
        }
    }
    if format == Format::OpenClaw && !manifest.is_null() {
        warnings.push("native OpenClaw plugin code is not loaded".into());
    }
    let mut skills = BTreeSet::new();
    let mut commands = BTreeSet::new();
    let declared = if portable {
        None
    } else {
        manifest.get("skills")
    };
    for path in roots(declared, "skills", format == Format::Claude)? {
        discover(&mut src, &path, false, &mut skills)?;
    }
    if !portable
        && declared.is_none()
        && skills.is_empty()
        && (src.kind(Path::new("SKILL.md"))?.is_some()
            || (manifest.is_null() && src.kind(Path::new("skills"))?.is_none()))
    {
        discover(&mut src, Path::new(""), false, &mut skills)?;
    }
    if format == Format::Claude || format == Format::Skills {
        for path in roots(manifest.get("commands"), "commands", false)? {
            discover(&mut src, &path, true, &mut commands)?;
        }
    }
    if skills.len() + commands.len() > 256 {
        return Err(Error::Limit);
    }
    let mut candidates = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    for (path, command) in skills
        .into_iter()
        .map(|p| (p, false))
        .chain(commands.into_iter().map(|p| (p, true)))
    {
        let candidate = match Candidate::read(&mut src, &path, command) {
            Ok(candidate) => candidate,
            Err(Error::Invalid(msg)) => {
                warnings.push(format!("{}: {msg}", path.display()));
                continue;
            }
            Err(e) => return Err(e),
        };
        if format == Format::Skills && candidate.info().openclaw {
            format = Format::OpenClaw;
        }
        let name = candidate.info().name.clone();
        if conflicts.contains(&name) {
            continue;
        }
        if candidates.remove(&name).is_some() {
            warnings.push(format!(
                "duplicate skill or command name '{name}': skipped all matches"
            ));
            conflicts.insert(name);
        } else {
            candidates.insert(name, candidate);
        }
    }
    let servers = mcp::discover(&mut src, &manifest, portable, &mut warnings)?;
    warnings.sort();
    warnings.dedup();
    if candidates.is_empty() && servers.is_empty() && warnings.is_empty() {
        return Err(Error::Invalid("no supported bundle components found"));
    }
    Ok(Bundle {
        format,
        skills: candidates.into_values().collect(),
        servers,
        warnings,
    })
}
