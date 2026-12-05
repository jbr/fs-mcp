//! An in-memory backend for exercising the tools through [`Backend`].

use super::{Backend, Error, Fetched, Stat};
use std::{collections::BTreeMap, future::Future};

/// Files held in memory under one scheme. It claims every path that starts with the
/// scheme, present or not.
#[derive(Debug, Clone)]
pub(crate) struct Memory {
    scheme: &'static str,
    files: BTreeMap<String, String>,
    /// Whether a miss is described by the files that do exist, as an embedder
    /// answering a mistyped name would.
    lists_on_miss: bool,
}

impl Memory {
    pub(crate) fn new(scheme: &'static str) -> Self {
        Self {
            scheme,
            files: BTreeMap::new(),
            lists_on_miss: false,
        }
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
        let dir = path.trim_end_matches('/');
        if self.files.keys().any(|file| {
            file.strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
        }) {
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
