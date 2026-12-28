//! Offline parsing of YAML frontmatter for skills and markdown commands.
//!
//! Supports Claude-style `SKILL.md` files, plain markdown commands (with or
//! without frontmatter) and `OpenClaw` `metadata.openclaw` requirements. Nothing
//! is executed and no environment is read; execution features are reported as
//! warnings and otherwise ignored. Errors are static strings that never echo
//! document content.

use serde::Serialize;
use yaml_serde::Value;

const MAX_FRONTMATTER: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 1024;
const MAX_LIST: usize = 64;
const MAX_ITEM: usize = 256;

/// Top-level keys that request execution behaviour this crate never honours.
const EXECUTION_KEYS: &[&str] = &[
    "hooks",
    "allowed-tools",
    "command-dispatch",
    "command-tool",
    "command-arg-mode",
    "user-invocable",
    "model",
    "context",
    "agent",
];

/// Runtime requirements declared by `OpenClaw` `metadata.openclaw`.
///
/// These are recorded for review only; they are never checked against the
/// host environment by this crate.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Requirements {
    /// Binaries that must all be on `PATH` (`requires.bins`).
    pub bins: Vec<String>,
    /// Binaries of which at least one must be on `PATH` (`requires.anyBins`).
    pub any_bins: Vec<String>,
    /// Environment variable names that must be set (`requires.env`).
    pub env: Vec<String>,
    /// Configuration keys that must be truthy (`requires.config`).
    pub config: Vec<String>,
    /// Operating systems the skill supports (`os`); empty means any.
    pub os: Vec<String>,
    /// Environment variable that holds the primary credential (`primaryEnv`).
    pub primary_env: Option<String>,
    /// Whether the skill asks to be always eligible (`always`).
    pub always: bool,
}

/// A validated skill or command document.
#[derive(Debug)]
pub(crate) struct Parsed<'a> {
    /// Validated name from frontmatter or the fallback.
    pub name: String,
    /// Single-line normalized description.
    pub description: String,
    /// Markdown body after the frontmatter, borrowed unchanged.
    pub body: &'a str,
    /// `OpenClaw` requirements, default when absent.
    pub requirements: Requirements,
    /// Non-fatal notes about ignored execution features.
    pub warnings: Vec<String>,
    /// Whether `metadata.openclaw` was present.
    pub openclaw: bool,
}

/// Parses a skill (`command == false`) or markdown command document.
///
/// `fallback` is used as the name when frontmatter has none and must itself be
/// valid. Commands without a description get one derived from the body.
pub(crate) fn parse<'a>(
    text: &'a str,
    fallback: &str,
    command: bool,
) -> Result<Parsed<'a>, &'static str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (yaml, body) = split(text)?;
    if body.len() > MAX_BODY {
        return Err("body exceeds 64 KiB");
    }

    let root = match yaml {
        Some(yaml) if !yaml.trim().is_empty() => {
            yaml_serde::from_str::<Value>(yaml).map_err(|_| "invalid frontmatter yaml")?
        }
        _ => Value::Null,
    };
    if !(root.is_null() || root.is_mapping()) {
        return Err("frontmatter must be a mapping");
    }
    // File hosts can offer enabled skills to the model automatically.
    if root
        .get("disable-model-invocation")
        .is_some_and(|v| v.as_bool() != Some(false))
    {
        return Err("manual-only instructions cannot be registered as model skills");
    }

    let name = match root.get("name") {
        None | Some(Value::Null) if valid_name(fallback) => fallback.to_owned(),
        None | Some(Value::Null) => return Err("invalid fallback name"),
        Some(value) => match value.as_str() {
            Some(name) if valid_name(name) => name.to_owned(),
            _ => return Err("invalid name"),
        },
    };

    let description = match root.get("description") {
        None | Some(Value::Null) if command => default_description(body, &name),
        None | Some(Value::Null) => return Err("description is required"),
        Some(value) => {
            normalize_description(value.as_str().ok_or("description must be a string")?)?
        }
    };

    let mut warnings: Vec<String> = EXECUTION_KEYS
        .iter()
        .copied()
        .filter(|key| root.get(key).is_some())
        .map(|key| format!("ignored execution feature `{key}`"))
        .collect();
    if body.contains("!`") {
        warnings.push("ignored inline shell execution in body".to_owned());
    }

    let (requirements, openclaw) = match root.get("metadata").and_then(|m| m.get("openclaw")) {
        None => (Requirements::default(), false),
        Some(value) => (parse_openclaw(value, &mut warnings)?, true),
    };

    Ok(Parsed {
        name,
        description,
        body,
        requirements,
        warnings,
        openclaw,
    })
}

/// Splits optional `---` frontmatter from the body, bounding the scan.
fn split(text: &str) -> Result<(Option<&str>, &str), &'static str> {
    let Some((first, rest)) = text.split_once('\n') else {
        return Ok((None, text));
    };
    if first.trim_end() != "---" {
        return Ok((None, text));
    }
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let (yaml, tail) = rest.split_at(offset);
            return Ok((Some(yaml), tail.strip_prefix(line).unwrap_or_default()));
        }
        offset += line.len();
        if offset > MAX_FRONTMATTER {
            return Err("frontmatter exceeds 16 KiB");
        }
    }
    Err("frontmatter is not terminated")
}

fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn normalize_description(raw: &str) -> Result<String, &'static str> {
    let description = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if description.is_empty() {
        Err("description is empty")
    } else if description.chars().count() > MAX_DESCRIPTION {
        Err("description exceeds 1024 characters")
    } else if description.chars().any(char::is_control) {
        Err("description contains control characters")
    } else {
        Ok(description)
    }
}

/// Uses the first non-empty body line (minus heading marks) for commands.
fn default_description(body: &str, name: &str) -> String {
    body.lines()
        .map(|line| line.trim().trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
        .and_then(|line| {
            let line: String = line.chars().take(MAX_DESCRIPTION).collect();
            normalize_description(&line).ok()
        })
        .unwrap_or_else(|| format!("Run the /{name} command"))
}

fn parse_openclaw(value: &Value, warnings: &mut Vec<String>) -> Result<Requirements, &'static str> {
    let nested;
    let value = match value {
        Value::String(raw) => {
            nested = yaml_serde::from_str::<Value>(raw).map_err(|_| "invalid metadata.openclaw")?;
            &nested
        }
        other => other,
    };
    if value.is_null() {
        return Ok(Requirements::default());
    }
    if !value.is_mapping() {
        return Err("metadata.openclaw must be a mapping");
    }
    if value.get("install").is_some() {
        warnings.push("ignored execution feature `metadata.openclaw.install`".to_owned());
    }

    let requires = value.get("requires");
    if requires.is_some_and(|r| !(r.is_null() || r.is_mapping())) {
        return Err("metadata.openclaw.requires must be a mapping");
    }
    let field = |key: &str| requires.and_then(|r| r.get(key));

    Ok(Requirements {
        bins: string_list(field("bins"), "invalid metadata.openclaw.requires.bins")?,
        any_bins: string_list(
            field("anyBins"),
            "invalid metadata.openclaw.requires.anyBins",
        )?,
        env: string_list(field("env"), "invalid metadata.openclaw.requires.env")?,
        config: string_list(field("config"), "invalid metadata.openclaw.requires.config")?,
        os: string_list(value.get("os"), "invalid metadata.openclaw.os")?,
        primary_env: match value.get("primaryEnv") {
            None | Some(Value::Null) => None,
            Some(v) => Some(item(v).ok_or("invalid metadata.openclaw.primaryEnv")?),
        },
        always: match value.get("always") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().ok_or("invalid metadata.openclaw.always")?,
        },
    })
}

fn string_list(value: Option<&Value>, error: &'static str) -> Result<Vec<String>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Sequence(items)) if items.len() <= MAX_LIST => {
            items.iter().map(|i| item(i).ok_or(error)).collect()
        }
        Some(_) => Err(error),
    }
}

fn item(value: &Value) -> Option<String> {
    let s = value.as_str()?.trim();
    (!s.is_empty() && s.len() <= MAX_ITEM && !s.chars().any(char::is_control)).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), &'static str>;

    #[test]
    fn openclaw_multiline_flow_with_trailing_commas() -> TestResult {
        let text = r#"---
name: github
description: "Interact with GitHub using the `gh` CLI."
metadata:
  {
    "openclaw":
      {
        "emoji": "🐙",
        "requires": { "bins": ["gh"], "anyBins": ["git", "jj",], "env": ["GH_TOKEN"], "config": ["github.enabled"], },
        "os": ["darwin", "linux"],
        "always": true,
        "primaryEnv": "GH_TOKEN",
        "install":
          [
            { "id": "brew", "kind": "brew", "formula": "gh", "bins": ["gh"] },
          ],
      },
  }
---
# GitHub
"#;
        let parsed = parse(text, "fallback", false)?;
        assert_eq!(parsed.name, "github");
        assert!(parsed.openclaw);
        assert_eq!(parsed.body, "# GitHub\n");
        assert_eq!(
            parsed.requirements,
            Requirements {
                bins: vec!["gh".into()],
                any_bins: vec!["git".into(), "jj".into()],
                env: vec!["GH_TOKEN".into()],
                config: vec!["github.enabled".into()],
                os: vec!["darwin".into(), "linux".into()],
                primary_env: Some("GH_TOKEN".into()),
                always: true,
            }
        );
        assert_eq!(
            parsed.warnings,
            ["ignored execution feature `metadata.openclaw.install`"]
        );

        let compact = "---\ndescription: d\nmetadata: {\"openclaw\":{\"requires\":{\"bins\":[\"gh\"]},\"primaryEnv\":\"X\"}}\n---\n";
        let parsed = parse(compact, "x", false)?;
        assert_eq!(parsed.requirements.bins, ["gh"]);
        assert_eq!(parsed.requirements.primary_env.as_deref(), Some("X"));
        Ok(())
    }

    #[test]
    fn claude_skill_with_fallback_name() -> TestResult {
        let parsed = parse(
            "---\ndescription: Does things.\n---\nBody",
            "my-skill",
            false,
        )?;
        assert_eq!(parsed.name, "my-skill");
        assert_eq!(parsed.description, "Does things.");
        assert_eq!(parsed.body, "Body");
        assert!(!parsed.openclaw);
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.requirements, Requirements::default());
        Ok(())
    }

    #[test]
    fn commands_with_and_without_frontmatter() -> TestResult {
        let bare = parse("# Review the diff\nCheck it.\n", "review", true)?;
        assert_eq!(bare.description, "Review the diff");
        assert_eq!(bare.body, "# Review the diff\nCheck it.\n");

        let text = "---\nallowed-tools: Bash(git:*)\nmodel: x\nhooks: {}\n---\n!`git diff`\n";
        let fm = parse(text, "diff", true)?;
        assert_eq!(fm.name, "diff");
        assert_eq!(fm.description, "!`git diff`");
        assert_eq!(
            fm.warnings,
            [
                "ignored execution feature `hooks`",
                "ignored execution feature `allowed-tools`",
                "ignored execution feature `model`",
                "ignored inline shell execution in body",
            ]
        );
        assert_eq!(
            parse("", "empty", true)?.description,
            "Run the /empty command"
        );
        assert_eq!(
            parse("plain", "x", false).err(),
            Some("description is required")
        );
        Ok(())
    }

    #[test]
    fn bom_crlf_folded_and_quoted_descriptions() -> TestResult {
        let text =
            "\u{feff}---\r\nname: demo\r\ndescription: >\r\n  folded\r\n  text\r\n---\r\nBody\r\n";
        let parsed = parse(text, "x", false)?;
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.description, "folded text");
        assert_eq!(parsed.body, "Body\r\n");

        let quoted = parse("---\ndescription: '  spaced \n\n  out '\n---\n", "x", false)?;
        assert_eq!(quoted.description, "spaced out");
        let literal = parse("---\ndescription: |\n  a\n  b\n---\n", "x", false)?;
        assert_eq!(literal.description, "a b");
        Ok(())
    }

    #[test]
    fn rejects_bad_names_and_descriptions() {
        let err = |text: &str, fallback: &str| parse(text, fallback, false).err();
        assert_eq!(
            err("---\nname: Bad_Name\ndescription: d\n---\n", "x"),
            Some("invalid name")
        );
        assert_eq!(
            err("---\nname: -lead\ndescription: d\n---\n", "x"),
            Some("invalid name")
        );
        assert_eq!(
            err("---\nname: 7\ndescription: d\n---\n", "x"),
            Some("invalid name")
        );
        assert_eq!(
            err("---\ndescription: d\n---\n", "Bad"),
            Some("invalid fallback name")
        );
        assert_eq!(
            err("---\ndescription: d\n---\n", ""),
            Some("invalid fallback name")
        );
        assert_eq!(
            err("---\ndescription: \"  \"\n---\n", "x"),
            Some("description is empty")
        );
        assert_eq!(
            err("---\ndescription: [a]\n---\n", "x"),
            Some("description must be a string")
        );
        let long = format!(
            "---\ndescription: {}\n---\n",
            "a".repeat(MAX_DESCRIPTION + 1)
        );
        assert_eq!(err(&long, "x"), Some("description exceeds 1024 characters"));
        assert_eq!(
            err("---\n- a\n---\n", "x"),
            Some("frontmatter must be a mapping")
        );
        assert_eq!(
            err("---\ndescription: d\n", "x"),
            Some("frontmatter is not terminated")
        );
        assert_eq!(
            err("---\na: [\n---\n", "x"),
            Some("invalid frontmatter yaml")
        );
        assert!(valid_name(&"a".repeat(MAX_NAME)));
        assert!(!valid_name(&"a".repeat(MAX_NAME + 1)));
    }

    #[test]
    fn enforces_size_bounds() {
        let frontmatter = format!("---\n{}---\n", "a: b\n".repeat(4000));
        assert_eq!(
            parse(&frontmatter, "x", true).err(),
            Some("frontmatter exceeds 16 KiB")
        );
        let body = "x".repeat(MAX_BODY + 1);
        assert_eq!(parse(&body, "x", true).err(), Some("body exceeds 64 KiB"));
    }

    #[test]
    fn rejects_malformed_openclaw_values() {
        let err = |meta: &str| {
            let text = format!("---\ndescription: d\nmetadata:\n  openclaw:\n{meta}---\n");
            parse(&text, "x", false).err()
        };
        assert_eq!(
            err("    requires:\n      bins: gh\n"),
            Some("invalid metadata.openclaw.requires.bins")
        );
        assert_eq!(
            err("    requires:\n      env: [1]\n"),
            Some("invalid metadata.openclaw.requires.env")
        );
        assert_eq!(
            err("    always: \"yes\"\n"),
            Some("invalid metadata.openclaw.always")
        );
        assert_eq!(err("    os: linux\n"), Some("invalid metadata.openclaw.os"));
        assert_eq!(
            err("    requires: [gh]\n"),
            Some("metadata.openclaw.requires must be a mapping")
        );
    }
}
