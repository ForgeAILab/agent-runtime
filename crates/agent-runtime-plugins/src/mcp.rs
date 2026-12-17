//! Declarative MCP review. No interpolation, spawning or network access.
use std::{collections::BTreeMap, fmt, path::Path};

use serde::Serialize;
use serde_json::Value;

use crate::{
    Error, Result,
    source::{Source, local},
};

/// A transport recognized during inspection. Authentication is host policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Transport {
    /// A local child process.
    Stdio,
    /// A streamable HTTP endpoint.
    StreamableHttp,
}

/// A declaration kept separate from any live MCP configuration.
#[derive(Serialize)]
pub struct Server {
    /// Server identifier within the bundle.
    pub name: String,
    /// The declared connection method.
    pub transport: Transport,
    #[serde(skip)]
    config: Value,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// Original server object for a trusted host to review. May contain secrets.
    /// Validate paths, permissions, arguments and authentication before use.
    pub fn untrusted_config(&self) -> &Value {
        &self.config
    }
}

fn transport(config: &Value) -> Option<Transport> {
    let string = |key: &str| {
        config
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|v| !v.trim().is_empty())
    };
    let declared = match config.get("type") {
        None => None,
        Some(v) => Some(v.as_str()?),
    };
    match (config.get("command"), config.get("url"), declared) {
        (Some(_), None, None | Some("stdio")) if string("command") => Some(Transport::Stdio),
        (None, Some(_), None | Some("http" | "streamable-http")) if string("url") => {
            Some(Transport::StreamableHttp)
        }
        _ => None,
    }
}

fn collect(
    value: &Value,
    servers: &mut BTreeMap<String, Server>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let map = value
        .get("mcpServers")
        .unwrap_or(value)
        .as_object()
        .ok_or(Error::Invalid("invalid MCP server map"))?;
    for (name, config) in map {
        if name == "$schema" {
            continue;
        }
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
            warnings.push("ignored MCP server with invalid name".into());
            continue;
        }
        let Some(transport) = transport(config) else {
            warnings.push(format!("unsupported MCP declaration for {name}"));
            continue;
        };
        if servers.len() >= 128 {
            return Err(Error::Limit);
        }
        if let Some(old) = servers.get(name) {
            if old.config != *config {
                return Err(Error::Invalid("conflicting MCP definitions"));
            }
            continue;
        }
        servers.insert(
            name.clone(),
            Server {
                name: name.clone(),
                transport,
                config: config.clone(),
            },
        );
    }
    Ok(())
}

pub(crate) fn discover(
    src: &mut Source,
    manifest: &Value,
    portable: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<Server>> {
    let mut servers = BTreeMap::new();
    let default = if portable { "mcp.json" } else { ".mcp.json" };
    let declared = if portable {
        None
    } else {
        manifest.get("mcpServers")
    };
    let mut paths = Vec::new();
    if let Some(items) = declared {
        for item in super::many(items) {
            if let Some(path) = item.as_str() {
                paths.push(local(path)?);
            } else if item.is_object() {
                collect(item, &mut servers, warnings)?;
            } else {
                warnings.push("unsupported mcpServers entry".into());
            }
        }
    }
    if src.kind(Path::new(default))?.is_some() && !paths.contains(&default.into()) {
        paths.push(default.into());
    }
    for path in paths {
        let value = match src.json(&path) {
            Ok(v) => v,
            Err(Error::Invalid(_)) => {
                warnings.push("ignored missing or invalid MCP document".into());
                continue;
            }
            Err(e) => return Err(e),
        };
        if portable && !crate::matching_schema(manifest, &value) {
            warnings.push("ignored incompatible portable MCP document".into());
            continue;
        }
        collect(&value, &mut servers, warnings)?;
    }
    Ok(servers.into_values().collect())
}
