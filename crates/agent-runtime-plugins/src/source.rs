//! Read only the selected local tree. Never open a symlink, FIFO or device.
//! The caller must keep the source directory stable during the read.
use std::fs::{self, File, FileType};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

use crate::{Error, Result};

pub(crate) struct Source {
    base: PathBuf,
    entries: usize,
    bytes: usize,
}

impl Source {
    pub(crate) fn root_name(&self) -> Option<&std::ffi::OsStr> {
        self.base.file_name()
    }

    pub(crate) fn new(root: &Path) -> Result<Self> {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(Error::Invalid("expected a local directory, not a link"));
        }
        Ok(Self {
            base: root.canonicalize()?,
            entries: 4096,
            bytes: 8 * 1024 * 1024,
        })
    }

    // Validate every path component, including the ancestors of custom roots.
    pub(crate) fn kind(&self, path: &Path) -> Result<Option<FileType>> {
        let mut current = self.base.clone();
        let mut kind = None;
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(Error::Invalid("path outside bundle"));
            };
            let name = name.to_str().ok_or(Error::Invalid("non-UTF-8 filename"))?;
            if name.contains(['\\', ':']) || name.chars().any(char::is_control) {
                return Err(Error::Invalid("invalid bundle filename"));
            }
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(m) if m.is_dir() || m.is_file() => kind = Some(m.file_type()),
                Ok(_) => return Err(Error::Invalid("links and special files are unsupported")),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(kind)
    }

    pub(crate) fn entries(&mut self, dir: &Path) -> Result<Vec<PathBuf>> {
        if !dir.as_os_str().is_empty() && !self.kind(dir)?.is_some_and(|k| k.is_dir()) {
            return Err(Error::Invalid("expected a bundle directory"));
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(self.base.join(dir))? {
            self.entries = self.entries.checked_sub(1).ok_or(Error::Limit)?;
            let name = entry?.file_name();
            if !name.to_string_lossy().starts_with('.') {
                paths.push(dir.join(name));
            }
        }
        paths.sort();
        Ok(paths)
    }

    pub(crate) fn text(&mut self, path: &Path, max: usize) -> Result<String> {
        if !self.kind(path)?.is_some_and(|k| k.is_file()) {
            return Err(Error::Invalid("expected a regular bundle file"));
        }
        let mut content = Vec::new();
        let max = max.min(self.bytes);
        File::open(self.base.join(path))?
            .take(max as u64 + 1)
            .read_to_end(&mut content)?;
        if content.len() > max {
            return Err(Error::Limit);
        }
        self.bytes -= content.len();
        String::from_utf8(content).map_err(|_| Error::Invalid("expected UTF-8 text"))
    }

    pub(crate) fn json(&mut self, path: &Path) -> Result<serde_json::Value> {
        let value: serde_json::Value = serde_json::from_str(&self.text(path, 256 * 1024)?)
            .map_err(|_| Error::Invalid("invalid JSON document"))?;
        if !value.is_object() {
            return Err(Error::Invalid("expected a JSON object"));
        }
        Ok(value)
    }
}

/// A manifest path is relative even when it begins with "./".
pub(crate) fn local(value: &str) -> Result<PathBuf> {
    let path = Path::new(value.strip_prefix("./").unwrap_or(value));
    if path.as_os_str().is_empty()
        || value.contains(['\\', ':'])
        || path
            .components()
            .any(|x| !matches!(x, Component::Normal(_)))
    {
        return Err(Error::Invalid("invalid bundle-relative path"));
    }
    Ok(path.to_owned())
}
