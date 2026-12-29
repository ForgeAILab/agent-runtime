use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use agent_runtime_ability::{Skill, SkillFile};
use agent_runtime_registry::RegistrySource;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{Error, Requirements, Result, frontmatter, source::Source};

/// Public review data. Instructions and supporting file contents are omitted.
#[derive(Debug, Serialize)]
pub struct SkillInfo {
    /// Installation directory name, taken from the declaration if present.
    pub name: String,
    /// Routing description supplied by the author.
    pub description: String,
    /// Path relative to the inspected directory.
    pub source: PathBuf,
    /// True when adapting a Markdown command.
    pub command: bool,
    /// True for files declaring OpenClaw metadata.
    pub openclaw: bool,
    /// The host decides whether these requirements are met.
    pub requirements: Requirements,
    /// Omitted features and differences from the source layout.
    pub warnings: Vec<String>,
    /// Supporting documents included in this import.
    pub references: Vec<PathBuf>,
    /// Fingerprint of the source, normalized instructions and reference files.
    pub sha256: String,
}

/// An immutable snapshot independent of later changes on disk.
#[derive(Serialize)]
pub struct Candidate {
    #[serde(flatten)]
    info: SkillInfo,
    #[serde(skip)]
    markdown: String,
    #[serde(skip)]
    files: BTreeMap<PathBuf, String>,
}

impl fmt::Debug for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.info.fmt(f)
    }
}

impl Candidate {
    pub(crate) fn read(src: &mut Source, path: &Path, command: bool) -> Result<Self> {
        let parent = path.parent().unwrap_or(Path::new(""));
        let fallback = if command {
            path.file_stem()
        } else {
            parent.file_name().or_else(|| src.root_name())
        };
        let fallback = fallback
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let text = src.text(path, 80 * 1024)?;
        // Claude command filenames often use underscores (e.g. clean_gone.md).
        // Only adapt inferred names. An explicit invalid name stays invalid.
        let inferred = fallback.to_ascii_lowercase().replace('_', "-");
        let parsed = frontmatter::parse(&text, &inferred, command).map_err(Error::Invalid)?;
        let mut warnings = parsed.warnings;
        if parsed.name != fallback {
            warnings.push("the imported name differs from the source path".into());
        }
        if parsed.body.contains("$ARGUMENTS") {
            warnings.push("command arguments remain literal text".into());
        }
        if [
            "{baseDir}",
            "{CLAUDE_PLUGIN_ROOT}",
            "{CLAUDE_PLUGIN_DATA}",
            "{PLUGIN_ROOT}",
        ]
        .iter()
        .any(|marker| parsed.body.contains(marker))
        {
            warnings.push("host path placeholders remain unresolved".into());
        }
        let mut files = BTreeMap::new();
        if !command {
            let refs = parent.join("references");
            if src.kind(&refs)?.is_some() {
                for p in src.entries(&refs)? {
                    if !src.kind(&p)?.is_some_and(|k| k.is_file())
                        || !matches!(
                            p.extension().and_then(|s| s.to_str()),
                            Some("md" | "txt" | "json" | "csv")
                        )
                    {
                        warnings.push("skipped unsupported reference".into());
                        continue;
                    }
                    if files.len() == 32 {
                        return Err(Error::Limit);
                    }
                    files.insert(
                        p.strip_prefix(parent).expect("child of skill").to_owned(),
                        src.text(&p, 256 * 1024)?,
                    );
                }
            }
            // Some Claude skills keep their guides next to SKILL.md. Only include
            // Markdown explicitly referenced in the skill, never arbitrary siblings.
            for sibling in src.entries(parent)? {
                if sibling == path || sibling == refs {
                    continue;
                }
                let Some(filename) = sibling.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if sibling.extension().is_some_and(|ext| ext == "md")
                    && parsed.body.contains(filename)
                    && src.kind(&sibling)?.is_some_and(|k| k.is_file())
                {
                    if files.len() == 32 {
                        return Err(Error::Limit);
                    }
                    files.insert(PathBuf::from(filename), src.text(&sibling, 256 * 1024)?);
                } else {
                    warnings.push(format!("{filename} excluded from instruction import"));
                }
            }
        }
        // Never recreate permissions or hooks in a host that might honor them.
        let markdown = format!(
            "---\nname: '{}'\ndescription: '{}'\n---\n{}",
            parsed.name,
            parsed.description.replace('\'', "''"),
            parsed.body
        );
        let mut hash = Sha256::new();
        let mut field = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        };
        field(b"agent-runtime-plugins/skill/v1");
        field(text.as_bytes());
        field(markdown.as_bytes());
        for (path, content) in &files {
            field(path.as_os_str().as_encoded_bytes());
            field(content.as_bytes());
        }
        Ok(Self {
            info: SkillInfo {
                name: parsed.name,
                description: parsed.description,
                source: path.into(),
                command,
                openclaw: parsed.openclaw,
                requirements: parsed.requirements,
                warnings,
                references: files.keys().cloned().collect(),
                sha256: agent_runtime_registry::hex_digest(&hash.finalize()),
            },
            markdown,
            files,
        })
    }

    /// Inspect metadata without exposing full instructions.
    pub fn info(&self) -> &SkillInfo {
        &self.info
    }

    /// Review the exact instructions that would be written.
    pub fn markdown(&self) -> &str {
        &self.markdown
    }

    /// Supporting reference text from the same snapshot.
    pub fn references(&self) -> &BTreeMap<PathBuf, String> {
        &self.files
    }

    /// Install a reviewed snapshot under an existing host-owned skills directory.
    /// Never replaces an existing skill. The returned ability remains unregistered.
    pub fn install(&self, root: &Path, reviewed_sha256: &str) -> Result<Skill> {
        if reviewed_sha256 != self.info.sha256 {
            return Err(Error::ReviewChanged);
        }
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(Error::Invalid("expected an existing skills directory"));
        }
        let dir = root.canonicalize()?.join(&self.info.name);
        fs::create_dir(&dir).map_err(|err| match err.kind() {
            std::io::ErrorKind::AlreadyExists => Error::AlreadyInstalled,
            _ => Error::Io(err),
        })?;
        let result = self.write_files(&dir);
        if result.is_err() {
            // Only called after successfully reserving a new directory.
            let _ = fs::remove_dir_all(dir);
        }
        result
    }

    fn write_files(&self, dir: &Path) -> Result<Skill> {
        let path = dir.join("SKILL.md");
        let mut skill = Skill::from_verified_file(
            &self.info.name,
            &self.info.description,
            &path,
            Sha256::digest(self.markdown.as_bytes()).into(),
        )
        .with_registry_source(RegistrySource::Host)
        .with_metadata("bundle.sha256", &self.info.sha256);
        if self.files.keys().any(|name| name.starts_with("references")) {
            fs::create_dir(dir.join("references"))?;
        }
        for (name, data) in &self.files {
            let reference = dir.join(name);
            write_new(&reference, data)?;
            skill = skill.with_file(SkillFile::new(name.to_string_lossy(), reference));
        }
        // Write the discovery marker last.
        write_new(&path, &self.markdown)?;
        Ok(skill)
    }
}

fn write_new(path: &Path, text: &str) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}
