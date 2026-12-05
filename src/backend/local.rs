//! The local filesystem, rooted where the server was started.

use super::{
    Backend, Entry, Error, Fetched, Kind, ListOptions, Query, Scan, SearchRoot, Stat,
    list::markdown_summary,
};
use anyhow::Context;
use ignore::WalkBuilder;
use std::{
    collections::HashSet,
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

    /// The whole local search, as one blocking section: resolve the roots into files,
    /// then read and match them in order until the scan's ceiling.
    fn search_blocking(
        &self,
        roots: &[SearchRoot],
        query: &Query,
        scan: &mut Scan,
    ) -> Result<(), Error> {
        let mut files = Vec::new();
        let mut seen = HashSet::new();

        for root in roots {
            let base_path = self.resolve(root.base());

            if !base_path.exists() {
                // A typo'd path that quietly returns "no matches" is the same
                // silent-failure shape as a truncation that does not say it
                // truncated: the answer looks like an answer.
                scan.add_missing_root(base_path.display().to_string());
                continue;
            }
            scan.add_searched_root(base_path.display().to_string());

            if root.glob().is_none() && base_path.is_file() {
                if seen.insert(base_path.clone()) {
                    files.push(base_path);
                }
                continue;
            }

            // The `ignore` crate's standard filters — the same `.gitignore` /
            // `.ignore` / hidden-file handling `list` uses. A hand-rolled
            // `read_dir` recursion here once knew only a few hardcoded directory
            // names, so it descended into gitignored trees (a project's own log
            // and build output) and could return runaway results.
            let walker = WalkBuilder::new(&base_path).standard_filters(true).build();
            for entry in walker.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if let Some(glob) = root.glob() {
                    let relative = path.strip_prefix(&base_path).unwrap_or(path);
                    if !glob.is_match_path(relative) {
                        continue;
                    }
                }
                if !query.wants_path(path) {
                    continue;
                }
                if seen.insert(path.to_path_buf()) {
                    files.push(path.to_path_buf());
                }
            }
        }

        scan.add_files(files.len());
        for file in &files {
            if scan.hit_ceiling() {
                break;
            }
            // Unreadable or non-UTF-8 (binary) files are skipped, not fatal: the walk
            // reaches more files than it used to, and one stray binary must not abort
            // the whole search.
            let Ok(content) = std::fs::read_to_string(file) else {
                continue;
            };
            query.scan_text(scan, &file.display().to_string(), &content)?;
        }

        Ok(())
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

    /// The walk is unfiltered by the pattern: a directory does not match a pattern
    /// that names files (`src/foo` against `**/*.rs`), so pruning on the pattern cut
    /// off every nested match — `src/**/*.rs` returned only the files directly in
    /// `src`, silently, as a listing that looked complete. The pattern is applied per
    /// entry instead, before any metadata or summary is read for it; gitignore and
    /// hidden-file pruning still keep `target/` out of the walk.
    async fn list(&self, dir: &str, options: &ListOptions) -> Result<Vec<Entry>, Error> {
        let base_path = self.resolve(dir);
        let options = options.clone();
        unblock(move || {
            let mut walker = WalkBuilder::new(&base_path);
            if !options.recursive {
                walker.max_depth(Some(1));
            }
            walker.standard_filters(true);

            let mut entries = Vec::new();
            for entry in walker.build().flatten() {
                if entry.path() == base_path {
                    continue;
                }
                let relative = pathdiff::diff_paths(entry.path(), &base_path)
                    .unwrap_or(entry.path().to_owned());
                if let Some(pattern) = &options.pattern
                    && !pattern.is_match_path(&relative)
                {
                    continue;
                }

                let file_type = entry.file_type();
                let kind = if file_type.is_some_and(|ft| ft.is_dir()) {
                    Kind::Directory
                } else if file_type.is_some_and(|ft| ft.is_file()) {
                    Kind::File
                } else {
                    Kind::Other
                };
                let mut listed = Entry::new(relative.display().to_string(), kind);

                if options.summary && kind != Kind::Directory {
                    listed.summary = markdown_summary(entry.path());
                }

                if options.metadata {
                    let metadata = entry.metadata().map_err(anyhow::Error::from)?;
                    listed.size = Some(metadata.len());
                    listed.created = Some(metadata.created().map_err(anyhow::Error::from)?);
                    listed.modified = Some(metadata.modified().map_err(anyhow::Error::from)?);
                }

                entries.push(listed);
            }
            Ok(entries)
        })
        .await
    }

    async fn search(
        &self,
        roots: &[SearchRoot],
        query: &Query,
        scan: &mut Scan,
    ) -> Result<(), Error> {
        let local = self.clone();
        let roots = roots.to_vec();
        let query = query.clone();
        let mut owned = std::mem::take(scan);
        *scan = unblock(move || {
            local.search_blocking(&roots, &query, &mut owned)?;
            Ok(owned)
        })
        .await?;
        Ok(())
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
