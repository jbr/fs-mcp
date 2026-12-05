//! Searching file text: what a search looks for ([`Query`]), where ([`SearchRoot`]), and
//! what it has found so far ([`Scan`]).
//!
//! The `search` tool turns a request into a query and roots, has each backend search the
//! roots it claims into one scan, and renders the scan. The local backend walks and reads
//! the filesystem itself; [`Backend::search`]'s default lists and reads through the
//! backend, and both match each file's text with [`Query::scan_text`].

use super::{Backend, Error, Glob, Kind, ListOptions};
use anyhow::anyhow;
use grep::matcher::Matcher;
use grep::regex::RegexMatcher;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

/// Bytes of context kept on each side of a match within a matched line, and the max
/// length of a (matchless) context line, before the rest is elided with `…`. A single
/// pathological line — a minified bundle, or a JSONL log entry that embeds a whole
/// prior tool result — must not be able to dominate (or blow up) the output.
pub(crate) const MATCH_CONTEXT: usize = 100;
pub(crate) const MAX_CONTEXT_LINE: usize = 200;

/// How far past `max_results` the scan keeps counting so the total it reports is a
/// real number rather than "at least the limit". Counting is nearly free once a file
/// has been read, but walking an entire monorepo after the caller already has all the
/// results they asked for is not — past this, the count is reported as `N+`.
const COUNT_CEILING: usize = 1000;

/// One requested place to search: a path as the request wrote it, and the glob written
/// after it, if any. `src/**/*.rs` is the base `src` and the glob `**/*.rs`.
#[derive(Debug, Clone)]
pub struct SearchRoot {
    base: String,
    glob: Option<Glob>,
}

impl SearchRoot {
    pub(crate) fn new(base: &str, glob: Option<Glob>) -> Self {
        Self {
            base: base.into(),
            glob,
        }
    }

    /// The path to search, as the request wrote it: a file, or a directory searched
    /// recursively.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// When present, only files whose path relative to [`base`](Self::base) matches are
    /// searched.
    pub fn glob(&self) -> Option<&Glob> {
        self.glob.as_ref()
    }
}

/// What a search looks for, decided once for the whole request.
#[derive(Debug, Clone)]
pub struct Query {
    pub(crate) matcher: RegexMatcher,
    pub(crate) pattern: String,
    pub(crate) case_sensitive: bool,
    pub(crate) include: Option<Vec<Glob>>,
    pub(crate) exclude: Option<Vec<Glob>>,
    pub(crate) context_before: usize,
    pub(crate) context_after: usize,
    pub(crate) line_numbers_only: bool,
}

impl Query {
    /// The regex searched for, in the Rust `regex` dialect: the request's alternatives
    /// joined, with any that were not valid regex already escaped to literal text.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Whether case matters, after smart case.
    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    /// Globs a walked file must match, by whole path or file name, to be searched.
    pub fn include(&self) -> Option<&[Glob]> {
        self.include.as_deref()
    }

    /// Globs that keep a walked file from being searched, by whole path or file name.
    pub fn exclude(&self) -> Option<&[Glob]> {
        self.exclude.as_deref()
    }

    /// Lines of context kept before each match.
    pub fn context_before(&self) -> usize {
        self.context_before
    }

    /// Lines of context kept after each match.
    pub fn context_after(&self) -> usize {
        self.context_after
    }

    /// Whether only the matching line numbers are wanted, not the lines.
    pub fn line_numbers_only(&self) -> bool {
        self.line_numbers_only
    }

    /// Match `text`, the contents of the file results name `path`, adding what it finds to
    /// `scan`: every match counted, and the matches and their context collected while the
    /// scan is under its result limit.
    pub fn scan_text(&self, scan: &mut Scan, path: &str, text: &str) -> Result<(), Error> {
        // In `line_numbers_only` the cap counts files, since that is the unit the
        // mode returns; in match mode it counts matches. Either way the scan keeps
        // *counting* past the cap so the header can be honest.
        let collecting = if self.line_numbers_only {
            scan.results.len() < scan.max_results
        } else {
            scan.collected < scan.max_results
        };

        let lines: Vec<&str> = text.lines().collect();
        let before = self.context_before;
        let after = self.context_after;
        let mut file_matches: Option<FileMatches> = None;
        let mut matched = false;

        for (line_idx, line) in lines.iter().enumerate() {
            if scan.hit_ceiling() {
                break;
            }

            let Some(m) = self
                .matcher
                .find(line.as_bytes())
                .map_err(|e| anyhow!("Matcher error: {}", e))?
            else {
                continue;
            };

            // Counted whether or not it is collected: the total is what tells a
            // caller their 20 results are 20 of 312.
            scan.total += 1;
            matched = true;
            if !collecting {
                continue;
            }
            if !self.line_numbers_only {
                if scan.collected >= scan.max_results {
                    continue;
                }
                scan.collected += 1;
            }

            let number = (line_idx + 1) as u64;
            let file = file_matches.get_or_insert_with(|| FileMatches::new(path));
            file.matches.insert(number);

            if self.line_numbers_only {
                continue;
            }

            // Lines land in a map keyed by line number, which is what makes
            // overlapping windows merge instead of repeat. Two matches three
            // lines apart used to print their blocks independently, so the lines
            // between them arrived twice — 27 printed lines where 21 were meant,
            // with the same line number appearing at two different places in the
            // output. `or_insert` also means a match line already placed is never
            // overwritten by its neighbour's view of it as mere context.
            let start = line_idx.saturating_sub(before);
            let end = (line_idx + 1 + after).min(lines.len());
            for (offset, context) in lines[start..end].iter().enumerate() {
                file.lines
                    .entry((start + offset + 1) as u64)
                    .or_insert_with(|| clamp_line(context));
            }

            // Window the matched line around the match so one giant line cannot
            // dominate. Short lines pass through whole, indentation included.
            file.lines
                .insert(number, window_match(line, m.start(), m.end()));
        }

        // Files past the cap still count toward the file total the header reports,
        // so "in 40 files, showing the first 20" is a true sentence.
        if matched {
            scan.files_with_matches += 1;
        }
        if let Some(file) = file_matches {
            scan.results.push(file);
        }

        Ok(())
    }

    /// Whether a file found by walking a root is searched: not under `.git`, `target` and
    /// the like, admitted by the include globs and not refused by the exclude globs
    /// (each tried against the whole path and the file name), and not a common binary
    /// type. A file a request names directly is searched without asking.
    pub fn wants(&self, path: &str) -> bool {
        self.wants_path(Path::new(path))
    }

    pub(crate) fn wants_path(&self, path: &Path) -> bool {
        // Default exclusions for common non-source directories, belt-and-suspenders
        // for repos with no .gitignore.
        let path_str = path.to_string_lossy();
        if ["/.git/", "/target/", "/node_modules/", "/.svn/", "/.hg/"]
            .iter()
            .any(|dir| path_str.contains(dir))
        {
            return false;
        }

        // `--include='*.rs'` is the dominant real idiom — 365 uses against 45 of
        // rg's `--type` names — and it is matched against the file name as often
        // as against the path, so both are tried.
        let name = path.file_name().map(Path::new).unwrap_or(path);
        if let Some(include) = &self.include {
            if !include
                .iter()
                .any(|g| g.is_match_path(path) || g.is_match_path(name))
            {
                return false;
            }
        }
        if let Some(exclude) = &self.exclude {
            if exclude
                .iter()
                .any(|g| g.is_match_path(path) || g.is_match_path(name))
            {
                return false;
            }
        }

        // Skip common binary extensions.
        match path.extension().and_then(|s| s.to_str()) {
            Some(ext) => !matches!(
                ext,
                "exe"
                    | "dll"
                    | "so"
                    | "dylib"
                    | "a"
                    | "o"
                    | "obj"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "bmp"
                    | "ico"
                    | "mp3"
                    | "mp4"
                    | "avi"
                    | "mov"
                    | "zip"
                    | "tar"
                    | "gz"
            ),
            // Files without extensions are usually text
            None => true,
        }
    }
}

/// Running state of one search: what has been collected, and how much exists. One scan
/// is shared by every backend a request reaches.
#[derive(Debug, Default)]
pub struct Scan {
    pub(crate) results: Vec<FileMatches>,
    /// Every match seen, including those past `max_results`.
    pub(crate) total: usize,
    /// Matches actually placed in `results`.
    pub(crate) collected: usize,
    /// Files with at least one match, including those past the cap.
    pub(crate) files_with_matches: usize,
    pub(crate) max_results: usize,
    /// Files the roots resolved to, whether or not the scan reached them.
    pub(crate) files: usize,
    /// The roots that exist, as results name them, for saying where a fruitless search
    /// looked.
    pub(crate) searched: Vec<String>,
    /// The roots that do not exist, as results name them.
    pub(crate) missing: Vec<String>,
}

impl Scan {
    pub(crate) fn new(max_results: usize) -> Self {
        Self {
            max_results,
            ..Self::default()
        }
    }

    /// Counting past the results the caller asked for is nearly free per file but
    /// not free per repo, so it stops here and the total is reported as `N+`.
    pub fn hit_ceiling(&self) -> bool {
        self.total >= COUNT_CEILING.max(self.max_results)
    }

    /// Record a root that exists, as results name it.
    pub fn add_searched_root(&mut self, root: impl Into<String>) {
        self.searched.push(root.into());
    }

    /// Record a root that does not exist, as results name it. The search goes on, and
    /// the result says which requested paths were not there.
    pub fn add_missing_root(&mut self, root: impl Into<String>) {
        self.missing.push(root.into());
    }

    /// Record how many files the roots resolved to, before any is read. The count is
    /// stated when nothing matched, so "no matches in 0 files" is told apart from "no
    /// matches in 300".
    pub fn add_files(&mut self, count: usize) {
        self.files += count;
    }
}

/// One file's contribution to the output: the union of every match's window,
/// keyed by line number so overlapping windows merge rather than repeat.
#[derive(Debug)]
pub(crate) struct FileMatches {
    pub(crate) path: String,
    pub(crate) lines: BTreeMap<u64, String>,
    pub(crate) matches: BTreeSet<u64>,
}

impl FileMatches {
    fn new(path: &str) -> Self {
        Self {
            path: path.to_string(),
            lines: BTreeMap::new(),
            matches: BTreeSet::new(),
        }
    }
}

/// [`Backend::search`]'s default: resolve each root with `stat`, list each directory root
/// recursively, `read` every candidate file in turn and match its text.
pub(crate) async fn by_reading<B: Backend + ?Sized>(
    backend: &B,
    roots: &[SearchRoot],
    query: &Query,
    scan: &mut Scan,
) -> Result<(), Error> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();

    for root in roots {
        let base = root.base();
        let stat = match backend.stat(base).await {
            Ok(stat) => stat,
            Err(Error::NotFound { .. }) => {
                scan.add_missing_root(backend.display(base));
                continue;
            }
            Err(e) => return Err(e),
        };
        scan.add_searched_root(backend.display(base));

        match (stat.kind, root.glob()) {
            (Kind::File, None) => {
                if seen.insert(base.to_string()) {
                    files.push(base.to_string());
                }
            }
            // A glob after a file: the local walk of a file yields the file itself, at
            // the empty relative path, so it is searched only if the glob matches that.
            (Kind::File, Some(glob)) => {
                if glob.is_match("") && query.wants(base) && seen.insert(base.to_string()) {
                    files.push(base.to_string());
                }
            }
            (Kind::Directory, glob) => {
                let options = ListOptions {
                    recursive: true,
                    pattern: glob.cloned(),
                    ..ListOptions::default()
                };
                let entries = match backend.list(base, &options).await {
                    Ok(entries) => entries,
                    Err(Error::Unsupported { .. }) => {
                        return Err(Error::message(format!(
                            "{} is a directory, and its backend cannot list one to search it",
                            backend.display(base)
                        )));
                    }
                    Err(e) => return Err(e),
                };
                for entry in entries {
                    if entry.kind != Kind::File || !entry.searchable {
                        continue;
                    }
                    if glob.is_some_and(|glob| !glob.is_match(&entry.path)) {
                        continue;
                    }
                    let path = join(base, &entry.path);
                    if query.wants(&path) && seen.insert(path.clone()) {
                        files.push(path);
                    }
                }
            }
            _ => {}
        }
    }

    scan.add_files(files.len());
    for path in &files {
        if scan.hit_ceiling() {
            break;
        }
        // An unreadable file is skipped, as the local search skips one.
        let Ok(fetched) = backend.read(path).await else {
            continue;
        };
        query.scan_text(scan, &backend.display(path), &fetched.contents)?;
    }

    Ok(())
}

/// An entry's path relative to `base`, as a path the backend can be asked for.
fn join(base: &str, relative: &str) -> String {
    if base.is_empty() || base == "." {
        relative.to_string()
    } else if base.ends_with('/') {
        format!("{base}{relative}")
    } else {
        format!("{base}/{relative}")
    }
}

/// The largest byte index `<= i` that is a UTF-8 char boundary of `s`.
fn floor_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The smallest byte index `>= i` that is a UTF-8 char boundary of `s`.
fn ceil_boundary(s: &str, mut i: usize) -> usize {
    let n = s.len();
    while i < n && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(n)
}

/// Trim a matched line to a `MATCH_CONTEXT`-byte window on each side of the match,
/// marking each elided end with `…`. Offsets are snapped to char boundaries so the
/// slice is always valid UTF-8. Short lines pass through unchanged.
pub(crate) fn window_match(line: &str, match_start: usize, match_end: usize) -> String {
    let line = line.trim_end();
    let lo = floor_boundary(line, match_start.saturating_sub(MATCH_CONTEXT));
    let hi = ceil_boundary(
        line,
        match_end.saturating_add(MATCH_CONTEXT).min(line.len()),
    );
    if lo == 0 && hi == line.len() {
        return line.to_string();
    }
    let mut out = String::new();
    if lo > 0 {
        out.push('…');
    }
    out.push_str(&line[lo..hi]);
    if hi < line.len() {
        out.push('…');
    }
    out
}

/// Truncate a (matchless) context line to `MAX_CONTEXT_LINE` bytes of *content*,
/// eliding the rest with `…`.
///
/// Leading whitespace is kept. It was stripped when this output was shaped for an
/// 8k context and every byte was worth arguing about; at 18.6% of the bytes of
/// this repo's source that looked like a large saving, but indentation is ~1 token
/// a line to any tokenizer with multi-space tokens — around 8% of a response, and
/// it buys back the two things trimming cost: a line that can be pasted into a
/// `write` unchanged, and agreement with `read`, which never trimmed. The indent
/// also does a share of the visual work the match delimiters were there for.
/// Trailing whitespace is invisible and has no such defence, so it still goes.
///
/// The byte budget is measured against the content rather than the whole line, so
/// a deeply nested line is not clipped early for being nested.
pub(crate) fn clamp_line(line: &str) -> String {
    let line = line.trim_end();
    let indent = line.len() - line.trim_start().len();
    if line.len() - indent <= MAX_CONTEXT_LINE {
        return line.to_string();
    }
    let hi = floor_boundary(line, indent + MAX_CONTEXT_LINE);
    format!("{}…", &line[..hi])
}
