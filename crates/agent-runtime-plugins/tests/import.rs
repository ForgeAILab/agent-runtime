use agent_runtime_plugins::{Error, Format, Transport, inspect};
use std::{fs, path::Path, process::Command};
use tempfile::tempdir;

fn put(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const DOC: &str = "---\nname: report\ndescription: The team's report\n---\nReport results.";
const CLAUDE: &str = ".claude-plugin/plugin.json";

#[test]
fn command_filenames_are_normalized_and_collisions_remain_visible() {
    let src = tempdir().unwrap();
    put(src.path(), CLAUDE, "{}");
    put(src.path(), "commands/clean_gone.md", "List stale branches.");
    let bundle = inspect(src.path()).unwrap();
    assert!(
        !bundle
            .skill("clean-gone")
            .unwrap()
            .info()
            .warnings
            .is_empty()
    );
    put(src.path(), "commands/clean-gone.md", "Other command.");
    let bundle = inspect(src.path()).unwrap();
    assert!(bundle.skill("clean-gone").is_err());
    assert!(bundle.warnings[0].contains("duplicate"));
}

#[test]
fn human_only_commands_cannot_become_automatically_invoked_skills() {
    let src = tempdir().unwrap();
    put(src.path(), CLAUDE, "{}");
    put(
        src.path(),
        "commands/deploy.md",
        "---\ndisable-model-invocation: true\n---\nDeploy a release.",
    );
    let bundle = inspect(src.path()).unwrap();
    assert!(bundle.skill("deploy").is_err());
    assert!(bundle.warnings[0].contains("manual-only"));
}

#[test]
fn openclaw_metadata_and_supporting_documents_are_reviewed() {
    let src = tempdir().unwrap();
    let dest = tempdir().unwrap();
    let dir = src.path();
    put(
        dir,
        "openclaw.plugin.json",
        r#"{"id":"sample","skills":["./packs"]}"#,
    );
    put(
        dir,
        "packs/old-name/SKILL.md",
        "---\nname: digest\ndescription: The team's digest\nmetadata: {openclaw: {requires: {bins: [rg], env: [NEWS_KEY]}, install: []}}\n---\nRead references/style.md",
    );
    put(
        dir,
        "packs/old-name/references/style.md",
        "Use short headings.",
    );
    put(dir, "packs/old-name/scripts/run.sh", "exit 1");
    let bundle = inspect(dir).unwrap();
    assert_eq!(bundle.format, Format::OpenClaw);
    let item = bundle.skill("digest").unwrap();
    assert_eq!(item.info().requirements.env, ["NEWS_KEY"]);
    assert_eq!(item.info().requirements.bins, ["rg"]);
    assert!(item.info().warnings.iter().any(|m| m.contains("scripts")));
    assert!(item.info().warnings.iter().any(|m| m.contains("install")));
    let reviewed = &item.info().sha256;
    assert_eq!(
        reviewed,
        "73e1d5aafcd792d7e1c50a6b6817549772e51ba601f77fc7138b6df6ee3281e6"
    );
    put(
        dir,
        "packs/old-name/references/style.md",
        "Different document.",
    );
    let changed = inspect(dir).unwrap();
    assert!(matches!(
        changed
            .skill("digest")
            .unwrap()
            .install(dest.path(), reviewed),
        Err(Error::ReviewChanged)
    ));
    assert!(!dest.path().join("digest").exists());
    // The original in-memory snapshot still installs exactly what was reviewed.
    let skill = item.install(dest.path(), reviewed).unwrap();
    assert_eq!(skill.load_instructions().unwrap(), item.markdown());
    assert!(item.markdown().contains("The team''s digest"));
    assert!(!item.markdown().contains("install"));
    assert_eq!(
        fs::read_to_string(&skill.files[0].path).unwrap(),
        "Use short headings."
    );
    assert!(!dest.path().join("digest/scripts").exists());
    put(dest.path(), "digest/SKILL.md", "Changed locally");
    assert!(skill.load_instructions().is_err());
    assert!(item.install(dest.path(), reviewed).is_err());
    assert_eq!(
        fs::read_to_string(dest.path().join("digest/SKILL.md")).unwrap(),
        "Changed locally"
    );
}

#[test]
fn claude_custom_roots_and_mcp_are_inspected_without_execution() {
    let src = tempdir().unwrap();
    let dir = src.path();
    put(
        dir,
        CLAUDE,
        r#"{"name":"demo","skills":["./another"],"commands":"./cmd/plan.md","mcpServers":[{"local":{"command":"never-run","args":["private-arg"],"env":{"KEY":"private-env"}}},"./config.json"]}"#,
    );
    put(
        dir,
        "config.json",
        r#"{"mcpServers":{"remote":{"type":"http","url":"https://private-url","headers":{"Authorization":"private-header"}}}}"#,
    );
    put(dir, "hooks/hooks.json", "ignored");
    put(dir, "skills/report/SKILL.md", DOC);
    put(
        dir,
        "another/brief/SKILL.md",
        "---\ndescription: Brief the owner\n---\nBrief.",
    );
    put(
        dir,
        "cmd/plan.md",
        "---\nallowed-tools: Bash\n---\nWrite a plan for $ARGUMENTS",
    );
    let bundle = inspect(dir).unwrap();
    assert_eq!(bundle.format, Format::Claude);
    assert_eq!(
        bundle
            .skills
            .iter()
            .map(|s| s.info().name.as_str())
            .collect::<Vec<_>>(),
        ["brief", "plan", "report"]
    );
    let plan = bundle.skill("plan").unwrap();
    assert!(plan.info().command);
    assert!(!plan.markdown().contains("allowed-tools"));
    assert!(plan.markdown().contains("$ARGUMENTS"));
    assert!(bundle.warnings.iter().any(|m| m.contains("hooks")));
    assert_eq!(bundle.servers[0].transport, Transport::Stdio);
    assert_eq!(bundle.servers[1].transport, Transport::StreamableHttp);
    assert_eq!(
        bundle.servers[1].untrusted_config()["url"],
        "https://private-url"
    );
    assert!(!format!("{bundle:?}").contains("private-"));
    assert!(!serde_json::to_string(&bundle).unwrap().contains("private-"));
}

#[test]
fn portable_and_codex_discovery_are_distinct() {
    let src = tempdir().unwrap();
    let dir = src.path();
    put(
        dir,
        ".codex-plugin/plugin.json",
        r#"{"name":"sample","skills":"./skills/"}"#,
    );
    put(dir, "skills/legacy/SKILL.md", DOC);
    put(dir, ".mcp.json", r#"{"linter":{"command":"lint"}}"#);
    let bundle = inspect(dir).unwrap();
    assert_eq!(bundle.format, Format::Codex);
    assert_eq!(bundle.servers[0].name, "linter");
    assert!(!bundle.skill("report").unwrap().info().warnings.is_empty());
    put(
        dir,
        "plugin.json",
        r#"{"$schema":"https://agent-plugins.org/schemas/1.1.0/plugin.schema.json","name":"demo"}"#,
    );
    put(
        dir,
        "mcp.json",
        r#"{"$schema":"https://agent-plugins.org/schemas/1.1.0/mcp.schema.json","mcpServers":{"docs":{"type":"streamable-http","url":"https://example.org"},"bad":{"type":"sse","url":"https://example.org"}}}"#,
    );
    let bundle = inspect(dir).unwrap();
    assert_eq!(bundle.format, Format::AgentPlugins);
    assert_eq!(bundle.servers.len(), 1);
    assert_eq!(bundle.servers[0].name, "docs");
    assert!(!bundle.warnings.is_empty());
    put(
        dir,
        "mcp.json",
        r#"{"mcpServers":{"a":{"command":"never"}}}"#,
    );
    let bundle = inspect(dir).unwrap();
    assert!(bundle.servers.is_empty());
    assert!(bundle.skill("report").is_ok());
}

#[test]
fn traversal_and_ambiguous_results_are_refused() {
    let src = tempdir().unwrap();
    let dir = src.path();
    for manifest in [
        r#"{"skills":"../private"}"#,
        r#"{"commands":"/tmp/outside"}"#,
        r#"{"mcpServers":".\\..\\other"}"#,
    ] {
        put(dir, CLAUDE, manifest);
        assert!(inspect(dir).is_err());
    }
    put(dir, CLAUDE, "{}");
    put(dir, "skills/a/SKILL.md", DOC);
    put(dir, "commands/report.md", "conflict");
    put(dir, "commands/other.md", "other");
    let bundle = inspect(dir).unwrap();
    assert!(bundle.skill("report").is_err());
    assert!(bundle.warnings[0].contains("duplicate"));
    assert!(bundle.skill("other").is_ok());
}

#[test]
fn referenced_sibling_guides_are_included_and_omissions_are_visible() {
    let src = tempdir().unwrap();
    let dir = src.path();
    put(
        dir,
        "SKILL.md",
        &format!("{DOC} Read [forms](FORMS.md) at {{baseDir}}."),
    );
    put(dir, "FORMS.md", "Forms");
    put(dir, "private.md", "Unrelated");
    let bundle = inspect(dir).unwrap();
    let skill = bundle.skill("report").unwrap();
    assert_eq!(skill.references().len(), 1);
    assert!(
        skill
            .info()
            .warnings
            .iter()
            .any(|w| w.contains("private.md"))
    );
    assert!(
        skill
            .info()
            .warnings
            .iter()
            .any(|w| w.contains("placeholders"))
    );
    let dest = tempdir().unwrap();
    skill.install(dest.path(), &skill.info().sha256).unwrap();
    assert!(dest.path().join("report/FORMS.md").is_file());
    assert!(!dest.path().join("report/private.md").exists());
    assert!(matches!(
        skill.install(dest.path(), &skill.info().sha256),
        Err(Error::AlreadyInstalled)
    ));
}

#[cfg(unix)]
#[test]
fn links_cannot_supply_components_or_redirect_installs() {
    use std::os::unix::fs::symlink;
    let src = tempdir().unwrap();
    let outside = tempdir().unwrap();
    put(outside.path(), "one/SKILL.md", DOC);
    symlink(outside.path(), src.path().join("skills")).unwrap();
    assert!(inspect(src.path()).is_err());
    let bundle = inspect(outside.path()).unwrap();
    let item = bundle.skill("report").unwrap();
    assert!(
        item.install(&src.path().join("skills"), &item.info().sha256)
            .is_err()
    );
    symlink(outside.path(), src.path().join("report")).unwrap();
    assert!(item.install(src.path(), &item.info().sha256).is_err());
    assert!(!outside.path().join("SKILL.md").exists());
}

#[test]
fn malformed_siblings_are_diagnosed_and_input_reads_are_bounded() {
    let src = tempdir().unwrap();
    let dir = src.path();
    put(dir, "skills/good/SKILL.md", DOC);
    put(
        dir,
        "skills/bad/SKILL.md",
        "---\nname: ../../other\ndescription: secret-body\n---\n",
    );
    let bundle = inspect(dir).unwrap();
    assert_eq!(bundle.skills.len(), 1);
    assert!(bundle.warnings[0].contains("skills/bad"));
    assert!(!bundle.warnings[0].contains("secret-body"));
    put(dir, "skills/bad/SKILL.md", &"x".repeat(80 * 1024 + 1));
    assert!(matches!(inspect(dir), Err(Error::Limit)));
}

#[test]
fn cli_review_precedes_install_and_rechecks_source() {
    let src = tempdir().unwrap();
    let dest = tempdir().unwrap();
    let dir = src.path();
    put(dir, "SKILL.md", DOC);
    let cli = |op: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-plugins"));
        command.arg(op).arg(dir);
        command
    };
    let review = cli("review").arg("report").output().unwrap();
    assert!(review.status.success());
    let json: serde_json::Value = serde_json::from_slice(&review.stdout).unwrap();
    let digest = json["skill"]["sha256"].as_str().unwrap();
    let install = || {
        cli("install")
            .args(["report", digest])
            .arg(dest.path())
            .output()
            .unwrap()
    };
    put(dir, "SKILL.md", &format!("{DOC} Changed"));
    assert!(!install().status.success());
    assert!(!dest.path().join("report").exists());
    put(dir, "SKILL.md", DOC);
    assert!(install().status.success());
    assert_eq!(
        fs::read_to_string(dest.path().join("report/SKILL.md")).unwrap(),
        json["markdown"]
    );
}
