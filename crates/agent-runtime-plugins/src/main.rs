//! Offline command-line host for inspecting bundles and importing skills.
use std::{env, path::Path, process::ExitCode};

use agent_runtime_plugins::{Error, Result, inspect};

const HELP: &str = "\
agent-plugins inspect <bundle-dir>
agent-plugins review <bundle-dir> <skill>
agent-plugins install <bundle-dir> <skill> <sha256> <skills-dir>

Review prints the normalized instructions and supporting text. Pass the
reviewed sha256 to install. The destination must be an existing directory.
Installation never enables skills, applies hooks or starts MCP servers.";

fn run(args: &[String]) -> Result<()> {
    let report = match args {
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{HELP}");
            return Ok(());
        }
        [op, root] if op == "inspect" => serde_json::to_value(inspect(root)?),
        [op, root, name] if op == "review" => {
            let bundle = inspect(root)?;
            let skill = bundle.skill(name)?;
            Ok(serde_json::json!({
                "skill":skill.info(), "markdown":skill.markdown(),
                "references":skill.references(), "bundle_warnings":bundle.warnings,
            }))
        }
        [op, root, name, digest, dest] if op == "install" => {
            let bundle = inspect(root)?;
            let skill = bundle.skill(name)?;
            skill.install(Path::new(dest), digest)?;
            Ok(serde_json::json!({"installed":name, "sha256":digest}))
        }
        _ => return Err(Error::Invalid(HELP)),
    }
    .map_err(|_| Error::Invalid("cannot encode review data"))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("JSON value")
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: std::result::Result<Vec<_>, _> =
        env::args_os().skip(1).map(|v| v.into_string()).collect();
    match args
        .map_err(|_| Error::Invalid("expected UTF-8 arguments"))
        .and_then(|args| run(&args))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agent-plugins: {error}");
            ExitCode::FAILURE
        }
    }
}
