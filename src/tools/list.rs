use crate::backend::{Error, Glob, Kind, ListOptions, ObjectSafeBackend};
use crate::tools::FsTools;
use anyhow::{Result, anyhow};
use clap::ArgAction;
use mcplease::{
    traits::{Tool, ToolMeta},
    types::{Example, RequestContext, ToolAnnotations},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use size::Size;

#[cfg(test)]
use crate::backend::{list::MAX_SUMMARY, summarize_markdown};

#[cfg(test)]
mod test;

/// List directory contents — recursive listing, glob patterns, optional metadata.
///
/// Gitignore-aware: skips paths matched by `.gitignore` and hidden entries like
/// `.git/`, so the output is the project's tracked tree rather than the whole
/// filesystem (e.g. `target/`, `node_modules/` are omitted). Prefer this over
/// shelling out to `ls`/`find` for orienting in a repository.
#[derive(Debug, Serialize, Deserialize, JsonSchema, clap::Args)]
#[serde(rename = "list")]
pub struct List {
    /// Directory path or glob pattern.
    /// Can be absolute, or relative to the server's root directory. Can include wildcards like 'src/**/*'.
    /// Defaults to the root directory if not provided
    pub path: Option<String>,

    /// Recurse into directories (only relevant if path does not contain a glob pattern)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[arg(long, action = ArgAction::SetTrue)]
    pub recursive: Option<bool>,

    /// Include metadata like file size and last modified
    #[arg(long, action = ArgAction::SetTrue)]
    pub include_metadata: Option<bool>,

    /// Append a one-line summary to each markdown file: its frontmatter
    /// `description`, else its first heading, else its first line of prose.
    /// Makes a directory of documents self-describing, so choosing what to read
    /// does not require reading.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[arg(long, action = ArgAction::SetTrue)]
    pub summary: Option<bool>,
}

impl ToolMeta for List {
    fn title() -> Option<&'static str> {
        Some("List directory")
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(ToolAnnotations {
            read_only_hint: Some(true),
            open_world_hint: Some(false),
            ..Default::default()
        })
    }

    fn examples() -> Vec<Example<Self>> {
        vec![
            Example {
                description: "Finding all rust files within a project, having already set context. Include metadata",
                item: Self {
                    path: Some("src/**/*.rs".into()),
                    recursive: None,
                    include_metadata: Some(true),
                    summary: None,
                },
            },
            Example {
                description: "recursively showing all files by absolute path",
                item: Self {
                    path: Some("/some/absolute/path".into()),
                    recursive: Some(true),
                    include_metadata: None,
                    summary: None,
                },
            },
            Example {
                description: "Summarizing a directory of markdown documents, so choosing what to read doesn't require reading",
                item: Self {
                    path: Some("docs".into()),
                    recursive: None,
                    include_metadata: None,
                    summary: Some(true),
                },
            },
        ]
    }
}

impl Tool<FsTools> for List {
    type Output = String;

    async fn execute(self, state: FsTools, _context: RequestContext) -> Result<String> {
        self.run(&state).await
    }
}

impl List {
    pub(crate) async fn run(self, state: &FsTools) -> Result<String> {
        // Routed on the path as written, before the glob is split off it: the base
        // alone may not be recognizable as the namespace the whole path names.
        let backend = state.backend_for(self.path.as_deref().unwrap_or("."));

        // Parse path to separate directory from glob pattern
        let (base_dir, pattern) = self.parse_path_and_pattern()?;
        let base = if base_dir.is_empty() { "." } else { base_dir };
        let display = backend.display(base);

        match backend.stat(base).await {
            Ok(stat) if stat.kind == Kind::Directory => {}
            Ok(_) | Err(Error::NotFound { detail: None }) => {
                return Err(anyhow!("Path is not a directory: {display}"));
            }
            Err(Error::NotFound {
                detail: Some(detail),
            }) => return Err(anyhow!(detail)),
            Err(e) => return Err(e.into_anyhow()),
        }

        let glob_pattern = pattern.map(compile_glob).transpose()?;

        let entries = self
            .build_entries(backend, base, &display, glob_pattern, &entry_prefix(base_dir))
            .await?;

        let content = format!(
            "{} entries under {}. Each path below is written the way this request \
             wrote its own path, so it can be passed straight back to another call:\n\n{}",
            entries.len(),
            display,
            entries.join("\n"),
        );

        Ok(content)
    }
}

/// What every entry is prefixed with: the directory part of the request's path
/// **as the caller wrote it**.
///
/// The prior format stated the base once (`All paths relative to /abs/base:`) and
/// then printed bare entries. Observed live 2026-08-26: a model dropped the header's
/// base and joined an entry to the repo root instead — two failed `read_image` calls
/// on `themes/Coldark/assets/coldark-banner.png` from a `list · assets/**/*`, then a
/// bash round to reconcile "the listing and the filesystem disagree". One header line
/// carrying load over hundreds of entries is the failure shape, and a stated-once base
/// is exactly what a later paste-the-path step loses. Prefixing instead makes each
/// entry independently valid: `assets/**/*` answers `assets/themes/…`.
///
/// A request that named no path (or named `.`) keeps bare relative entries — those
/// already resolve against the server's root directory, which is what the next
/// call resolves against too.
///
/// A scheme's `//` (`docs://`) is part of its name rather than a run of separators,
/// so a base ending in `:` and slashes is kept as written.
fn entry_prefix(base_dir: &str) -> String {
    let trimmed = base_dir.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        String::new()
    } else if trimmed.ends_with(':') && trimmed.len() < base_dir.len() {
        base_dir.to_string()
    } else {
        format!("{trimmed}/")
    }
}

impl List {
    /// Parse a path string that might contain glob patterns
    /// Returns (base_directory_path, optional_pattern)
    fn parse_path_and_pattern(&self) -> Result<(&str, Option<&str>)> {
        let path_str = self.path.as_deref().unwrap_or(".");

        // Check if path contains glob patterns
        if path_str.contains(is_glob_char) {
            // Extract the directory part (everything before the first glob character)
            let mut split_pos = None;
            for (i, char) in path_str.char_indices() {
                if is_glob_char(char) {
                    // Find the last path separator before this position
                    if let Some(sep_pos) = path_str[..i].rfind('/') {
                        split_pos = Some(sep_pos);
                    } else if let Some(sep_pos) = path_str[..i].rfind('\\') {
                        split_pos = Some(sep_pos);
                    }
                    break;
                }
            }

            let (dir_part, pattern_part) = if let Some(pos) = split_pos {
                // A separator that ends a run stays with the base: `docs://*` is the
                // base `docs://`, since `docs:/` is not the directory that was meant.
                if path_str[..pos].ends_with(['/', '\\']) {
                    (&path_str[..=pos], &path_str[pos + 1..])
                } else {
                    (&path_str[..pos], &path_str[pos + 1..])
                }
            } else {
                // Pattern starts from the beginning, use current directory
                ("", path_str)
            };

            Ok((dir_part, Some(pattern_part)))
        } else {
            // No glob pattern, just a regular path
            Ok((path_str, None))
        }
    }

    fn recursive(&self) -> bool {
        self.recursive.unwrap_or_default()
    }

    fn include_metadata(&self) -> bool {
        self.include_metadata.unwrap_or_default()
    }

    fn summary(&self) -> bool {
        self.summary.unwrap_or_default()
    }

    /// The listing as lines, sorted. The backend applies the request's options; the
    /// glob is applied here as well, to whatever comes back, so a backend that ignores
    /// it is still filtered by it.
    async fn build_entries(
        &self,
        backend: &dyn ObjectSafeBackend,
        base: &str,
        display: &str,
        glob_pattern: Option<Glob>,
        prefix: &str,
    ) -> Result<Vec<String>> {
        let options = ListOptions {
            // A pattern may reach any depth, so a request carrying one walks the
            // whole tree, and the pattern decides which entries stay.
            recursive: glob_pattern.is_some() || self.recursive(),
            metadata: self.include_metadata(),
            summary: self.summary(),
            pattern: glob_pattern.clone(),
        };
        let listed = match backend.list(base, &options).await {
            Ok(listed) => listed,
            Err(Error::Unsupported { .. }) => {
                return Err(anyhow!("list is not supported for {display}"));
            }
            Err(e) => return Err(e.into_anyhow()),
        };

        let mut entries = Vec::new();
        let formatter = timeago::Formatter::new();
        for entry in listed {
            // Matched against the path *relative to the base*, which is what the
            // pattern was written against: the caller wrote `**/*.rs` beside a
            // base of `src`, not against an absolute path they never typed.
            if let Some(pattern) = &glob_pattern
                && !pattern.is_match(&entry.path)
            {
                continue;
            }

            let slash = if entry.kind == Kind::Directory { "/" } else { "" };

            let summary_string = match &entry.summary {
                Some(summary) if self.summary() => format!("  — {summary}"),
                _ => String::new(),
            };

            let mut metadata_string = String::new();
            if self.include_metadata() {
                if let Some(size) = entry.size {
                    metadata_string.push_str(&format!(" | {}", Size::from_bytes(size)));
                }
                if let Some(created) = entry.created {
                    let created = formatter.convert(created.elapsed()?);
                    metadata_string.push_str(&format!(" | created {created}"));
                }
                if let Some(modified) = entry.modified {
                    let modified = formatter.convert(modified.elapsed()?);
                    metadata_string.push_str(&format!(" | modified {modified}"));
                }
            }

            entries.push(format!(
                "{prefix}{}{slash}{metadata_string}{summary_string}",
                entry.path
            ));
        }
        entries.sort();
        Ok(entries)
    }
}

/// The characters that make a path a pattern rather than a directory name.
/// `{` is here because brace alternation is a common first instinct —
/// `{assets,docs}/**/*.{png,jpg}` — and without it the whole group was read as a
/// literal directory and answered "Path is not a directory".
fn is_glob_char(c: char) -> bool {
    matches!(c, '*' | '?' | '[' | '{')
}

/// `globset` rather than `glob`: the latter has no brace alternation at all, so
/// it compiled `{a,b}` without complaint and then matched nothing.
/// `literal_separator` keeps `*` from crossing a `/`, so `*.rs` means the files
/// here and `**/*.rs` means the ones below too.
fn compile_glob(pattern: &str) -> Result<Glob> {
    Glob::new(pattern)
}
