//! An in-memory backend for exercising the tools through [`Backend`].

use super::{Backend, Entry, Error, Fetched, ListOptions, Stat, summarize_markdown};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
};

/// Files held in memory under one scheme. It claims every path that starts with the
/// scheme, present or not.
#[derive(Debug, Clone)]
pub(crate) struct Memory {
    scheme: &'static str,
    files: BTreeMap<String, String>,
    /// Whether a miss is described by the files that do exist, as an embedder
    /// answering a mistyped name would.
    lists_on_miss: bool,
    /// Files listed as [unsearchable](Entry::unsearchable).
    unsearchable: BTreeSet<String>,
}

impl Memory {
    pub(crate) fn new(scheme: &'static str) -> Self {
        Self {
            scheme,
            files: BTreeMap::new(),
            lists_on_miss: false,
            unsearchable: BTreeSet::new(),
        }
    }

    /// Add a file that a search walking its directory leaves out.
    pub(crate) fn with_unsearchable_file(mut self, path: &str, contents: &str) -> Self {
        self.unsearchable.insert(path.into());
        self.with_file(path, contents)
    }

    /// Describe every miss by listing the files that exist.
    pub(crate) fn listing_on_miss(mut self) -> Self {
        self.lists_on_miss = true;
        self
    }

    fn miss(&self, path: &str) -> Error {
        if self.lists_on_miss {
            let files = self.files.keys().cloned().collect::<Vec<_>>().join(", ");
            Error::not_found_with(format!("nothing at {path}. Files: {files}"))
        } else {
            Error::not_found()
        }
    }

    /// Add a file at `path`, which includes the scheme.
    pub(crate) fn with_file(mut self, path: &str, contents: &str) -> Self {
        self.files.insert(path.into(), contents.into());
        self
    }
}

impl Backend for Memory {
    fn claims(&self, spec: &str) -> bool {
        spec.starts_with(self.scheme)
    }

    fn display(&self, path: &str) -> String {
        path.into()
    }

    async fn stat(&self, path: &str) -> Result<Stat, Error> {
        if self.files.contains_key(path) {
            return Ok(Stat::file());
        }
        let dir = dir_prefix(path);
        if self.files.keys().any(|file| file.starts_with(&dir)) {
            return Ok(Stat::directory());
        }
        Err(self.miss(path))
    }

    async fn read(&self, path: &str) -> Result<Fetched, Error> {
        self.files
            .get(path)
            .map(Fetched::new)
            .ok_or_else(|| self.miss(path))
    }

    /// Ignores `options.pattern`, which a backend may: the tool filters regardless.
    async fn list(&self, dir: &str, options: &ListOptions) -> Result<Vec<Entry>, Error> {
        let dir = dir_prefix(dir);
        let mut entries = Vec::new();
        let mut directories = BTreeSet::new();
        for (path, contents) in &self.files {
            let Some(relative) = path.strip_prefix(&dir) else {
                continue;
            };
            let parts: Vec<&str> = relative.split('/').collect();
            let depth = if options.recursive { parts.len() } else { 1 };
            for end in 1..parts.len().min(depth + 1) {
                let directory = parts[..end].join("/");
                if directories.insert(directory.clone()) {
                    entries.push(Entry::directory(directory));
                }
            }
            if parts.len() > depth {
                continue;
            }
            let mut entry = Entry::file(relative);
            if options.metadata {
                entry = entry.with_size(contents.len() as u64);
            }
            if options.summary
                && relative.ends_with(".md")
                && let Some(summary) = summarize_markdown(contents)
            {
                entry = entry.with_summary(summary);
            }
            if self.unsearchable.contains(path) {
                entry = entry.unsearchable();
            }
            entries.push(entry);
        }
        Ok(entries)
    }
}

/// What every path under the directory `dir` starts with: `dir` with one trailing `/`,
/// keeping a scheme's `//`.
fn dir_prefix(dir: &str) -> String {
    if dir.ends_with('/') {
        dir.to_string()
    } else {
        format!("{dir}/")
    }
}

/// A backend with only the required operations, over a [`Memory`]'s files.
pub(crate) struct ReadOnly(pub(crate) Memory);

impl Backend for ReadOnly {
    fn claims(&self, spec: &str) -> bool {
        self.0.claims(spec)
    }

    fn display(&self, path: &str) -> String {
        self.0.display(path)
    }

    async fn stat(&self, path: &str) -> Result<Stat, Error> {
        self.0.stat(path).await
    }

    async fn read(&self, path: &str) -> Result<Fetched, Error> {
        self.0.read(path).await
    }
}

/// Run a future to completion on a fresh current-thread runtime, for tests that call a
/// tool's `run` directly.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}
