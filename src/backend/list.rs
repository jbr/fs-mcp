//! What [`Backend::list`](super::Backend::list) is asked for and answers with.

use super::{Glob, Kind};
use std::{path::Path, time::SystemTime};

/// What a listing should contain and carry.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ListOptions {
    /// Every entry below the directory, not only its children. Set when the request
    /// asked for it, and whenever it carries a glob, since a glob may reach any depth.
    pub recursive: bool,

    /// Fill each entry's [`size`](Entry::size), [`created`](Entry::created) and
    /// [`modified`](Entry::modified), as far as the backend knows them.
    pub metadata: bool,

    /// Fill each file entry's [`summary`](Entry::summary).
    pub summary: bool,

    /// The glob the request wrote after the directory, if any. Only entries whose relative
    /// path it matches are wanted, so a backend may leave the rest out and skip the work of
    /// filling them; the tool applies it to whatever comes back either way.
    pub pattern: Option<Glob>,
}

/// One entry of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry {
    /// The path relative to the listed directory, `/`-separated, with no trailing `/`.
    pub path: String,

    /// A directory is shown with a trailing `/`.
    pub kind: Kind,

    /// Bytes.
    pub size: Option<u64>,

    pub created: Option<SystemTime>,

    pub modified: Option<SystemTime>,

    /// One line saying what the entry is, shown after it when the request asked for
    /// summaries.
    pub summary: Option<String>,

    /// Whether a search walking the directory reads this entry. `false` for something
    /// that is costly to read or is not text worth matching; it is still listed, and a
    /// search that names it directly still reads it. Only consulted by
    /// [`Backend::search`](super::Backend::search)'s default.
    pub searchable: bool,
}

impl Entry {
    pub fn new(path: impl Into<String>, kind: Kind) -> Self {
        Self {
            path: path.into(),
            kind,
            size: None,
            created: None,
            modified: None,
            summary: None,
            searchable: true,
        }
    }

    pub fn file(path: impl Into<String>) -> Self {
        Self::new(path, Kind::File)
    }

    pub fn directory(path: impl Into<String>) -> Self {
        Self::new(path, Kind::Directory)
    }

    pub fn with_size(mut self, bytes: u64) -> Self {
        self.size = Some(bytes);
        self
    }

    pub fn with_created(mut self, created: SystemTime) -> Self {
        self.created = Some(created);
        self
    }

    pub fn with_modified(mut self, modified: SystemTime) -> Self {
        self.modified = Some(modified);
        self
    }

    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Leave this entry out of searches that walk its directory; see
    /// [`searchable`](Self::searchable).
    pub fn unsearchable(mut self) -> Self {
        self.searchable = false;
        self
    }
}

/// Longest summary line kept; past this the rest is elided with `…`. A directory
/// listing's value is that it fits in one screen, so one file with a long first
/// paragraph must not be able to dominate it.
pub(crate) const MAX_SUMMARY: usize = 160;

/// A one-line description of a markdown file, in preference order: the YAML
/// frontmatter's `description`, then the first ATX heading, then the first line of
/// prose. `None` for a non-markdown file, an unreadable one, or one with nothing to
/// say.
///
/// Only markdown is summarized: for source files the first heading has no analogue,
/// and guessing one (a doc comment? the first item?) is a language question this tool
/// has no parser for.
pub(crate) fn markdown_summary(path: &Path) -> Option<String> {
    if !matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("md") | Some("markdown")
    ) {
        return None;
    }
    // The whole file is not needed and a listing may touch hundreds of them, so read
    // a bounded head — a description that isn't in the first 4 KiB isn't a summary.
    let contents = read_head(path, 4096)?;
    summarize_markdown(&contents)
}

/// Up to `limit` bytes of `path`, truncated at a UTF-8 boundary.
fn read_head(path: &Path, limit: usize) -> Option<String> {
    use std::io::Read;
    let mut buf = vec![0u8; limit];
    let mut file = std::fs::File::open(path).ok()?;
    let mut filled = 0;
    while filled < limit {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The summary rule `list` applies to a markdown file, over already-read text: the YAML
/// frontmatter's `description` (or `summary`), then the first ATX heading, then the first
/// line of prose, clamped to one short line. `None` when the text has nothing to say.
///
/// Public so a [`Backend`](super::Backend) holding markdown can summarize the head of a
/// file the way the local backend does. One with its own description of an entry returns
/// that instead.
pub fn summarize_markdown(contents: &str) -> Option<String> {
    let mut lines = contents.lines().peekable();

    // Frontmatter, when the file opens with one: a `description:` there is the
    // author's own one-line summary and outranks anything derived.
    if lines.peek().is_some_and(|line| line.trim_end() == "---") {
        lines.next();
        for line in lines.by_ref() {
            let trimmed = line.trim_end();
            if trimmed == "---" || trimmed == "..." {
                break;
            }
            if let Some(rest) = trimmed
                .strip_prefix("description:")
                .or_else(|| trimmed.strip_prefix("summary:"))
            {
                let value = rest.trim().trim_matches(['"', '\'']).trim();
                if !value.is_empty() {
                    return Some(clamp(value));
                }
            }
        }
    }

    // Otherwise the first heading, else the first line of prose. Fenced code is
    // skipped so a file opening with a code block doesn't summarize as `” ```rust ”`.
    let mut in_fence = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        let text = trimmed.trim_start_matches('#').trim();
        if !text.is_empty() {
            return Some(clamp(text));
        }
    }
    None
}

/// Truncate to [`MAX_SUMMARY`] bytes at a char boundary, marking the elision.
fn clamp(text: &str) -> String {
    if text.len() <= MAX_SUMMARY {
        return text.to_string();
    }
    let mut cut = MAX_SUMMARY;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", text[..cut].trim_end())
}
