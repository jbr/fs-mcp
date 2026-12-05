//! The local filesystem, rooted where the server was started.

use super::{Backend, Error, Fetched, Kind, Stat};
use anyhow::Context;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// The local filesystem. It claims every path, so it is the backend of last resort.
///
/// A path is absolute, or relative to `root`, after `~` expansion. Each operation runs as
/// one section on tokio's blocking pool: the work is synchronous `std::fs`, which must not
/// stall the executor other calls share.
#[derive(Debug, Clone)]
pub(crate) struct Local {
    root: Arc<Path>,
}

impl Local {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: normalize_path(root).into(),
        }
    }

    /// Resolve a path as a call gave it: `~` expanded, then taken as-is if absolute and
    /// against the root otherwise.
    pub(crate) fn resolve(&self, path_str: &str) -> PathBuf {
        let path = PathBuf::from(&*shellexpand::tilde(path_str));
        normalize_path(&self.root.join(path))
    }
}

impl Backend for Local {
    fn claims(&self, _spec: &str) -> bool {
        true
    }

    fn display(&self, path: &str) -> String {
        self.resolve(path).display().to_string()
    }

    /// A path whose metadata cannot be read at all (a dangling symlink, an entry under a
    /// directory this process may not search) is `NotFound`, as `Path::exists` treats it.
    async fn stat(&self, path: &str) -> Result<Stat, Error> {
        let path = self.resolve(path);
        unblock(move || {
            let metadata = std::fs::metadata(&path).map_err(|_| Error::not_found())?;
            Ok(Stat::new(if metadata.is_dir() {
                Kind::Directory
            } else if metadata.is_file() {
                Kind::File
            } else {
                Kind::Other
            }))
        })
        .await
    }

    async fn read(&self, path: &str) -> Result<Fetched, Error> {
        let path = self.resolve(path);
        unblock(move || {
            // Existence is decided by `exists`, not by the read's own error, so a path whose
            // metadata cannot be read is "does not exist" (and is reconsidered as
            // `path:range`), as it always has been.
            if !path.exists() {
                return Err(Error::not_found());
            }
            let contents = std::fs::read_to_string(&path)
                .with_context(|| format!("Unable to read {}", path.display()))?;
            Ok(Fetched::new(contents))
        })
        .await
    }
}

async fn unblock<T: Send + 'static>(
    body: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(body)
        .await
        .map_err(|e| Error::Other(e.into()))?
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut components = path.components().peekable();
    let mut ret = if let Some(c @ Component::Prefix(..)) = components.peek().cloned() {
        components.next();
        PathBuf::from(c.as_os_str())
    } else {
        PathBuf::new()
    };

    for component in components {
        match component {
            Component::Prefix(..) => unreachable!(),
            Component::RootDir => {
                ret.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                ret.pop();
            }
            Component::Normal(c) => {
                ret.push(c);
            }
        }
    }
    ret
}
