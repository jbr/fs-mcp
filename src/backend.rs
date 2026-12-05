//! Where the text a path names comes from.
//!
//! Every tool answers through a [`Backend`]. [`FsTools::new`](crate::FsTools::new) starts
//! with one, the local filesystem rooted where the server was started, and it claims every
//! path. An embedder layers others over it with
//! [`FsTools::layer`](crate::FsTools::layer): each request path is offered to the layers
//! in order, most recently added first, and the first that [claims](Backend::claims) it
//! answers every operation on it. The local filesystem answers whatever no layer claims.
//!
//! A backend receives the path as the request wrote it. Routing happens on the whole string
//! before a tool splits anything off it, so `docs://guide.md:10-20` is offered to the
//! backends whole, and the one that claims it is then asked for `docs://guide.md`.
//! Tilde expansion and joining onto the root are the local backend's own, not the router's.
//!
//! The tools own their grammar and their output: the `path:range` suffix, line numbering,
//! `max_length` and the frames around each file, the glob after a listed or searched path,
//! the list header and the search rendering are applied to what a backend returns, the same
//! way for every backend.

use anyhow::anyhow;
use globset::{GlobBuilder, GlobMatcher};
use std::{fmt, future::Future, path::Path};

pub(crate) mod list;
mod local;
mod object_safe;
pub(crate) mod search;
#[cfg(test)]
pub(crate) mod testing;

pub use list::{Entry, ListOptions, summarize_markdown};
pub(crate) use local::Local;
pub(crate) use object_safe::ObjectSafeBackend;
pub use search::{Query, Scan, SearchRoot};

/// A source of files the tools can operate on.
///
/// Implement it with ordinary `async fn`s; the returned futures must be `Send`. A read-only
/// backend implements [`claims`](Self::claims), [`display`](Self::display),
/// [`stat`](Self::stat) and [`read`](Self::read). With [`list`](Self::list) as well, it can
/// be listed and searched.
///
/// `path` in every operation is the path as the request wrote it (for a `read` of
/// `path:range`, the part before the range). What it means is the backend's business.
///
/// [`FsTools::layer`](crate::FsTools::layer) takes the backend by value. To share one
/// between several `FsTools`, implement `Backend` on a handle that is cheap to clone,
/// such as a struct around an `Arc` of the shared state.
pub trait Backend: Send + Sync + 'static {
    /// Whether this backend answers for `spec`, the path exactly as the request wrote it.
    ///
    /// Synchronous and free of I/O: it is asked of every layer for every path in a
    /// request. A backend that owns a namespace (a scheme like `docs://`) claims all
    /// of it, including paths that do not exist there, so a mistyped path in that
    /// namespace is answered "not found" by this backend instead of being looked up on the
    /// local filesystem. The router does not enforce that; it is each backend's to keep.
    fn claims(&self, spec: &str) -> bool;

    /// How results name `path`. The local backend shows the absolute path it resolved to;
    /// most other backends show the path unchanged.
    fn display(&self, path: &str) -> String;

    /// What is at `path`, or [`Error::NotFound`].
    fn stat(&self, path: &str) -> impl Future<Output = Result<Stat, Error>> + Send;

    /// The full text at `path`, or [`Error::NotFound`].
    ///
    /// `NotFound` is what lets `read` retry `notes.md:10-20` as lines 10 through 20 of
    /// `notes.md`. Any other error is reported for the path as written and the string is
    /// never reconsidered, so a name that merely looks like it ends in a range
    /// (`ssh://host:22`) is not split while it exists. A backend that can say more than
    /// "does not exist" (what does exist nearby, say) returns
    /// [`Error::not_found_with`]; `read` shows that text in place of its own.
    fn read(&self, path: &str) -> impl Future<Output = Result<Fetched, Error>> + Send;

    /// The entries under the directory `dir`: its children, or with
    /// [`options.recursive`](ListOptions::recursive) everything below it, each with a path
    /// relative to `dir`.
    ///
    /// Which entries a listing contains is the backend's policy (the local backend leaves
    /// out what `.gitignore` excludes, and hidden files). Order does not matter; the tool
    /// sorts. The default answers [`Error::Unsupported`].
    fn list(
        &self,
        dir: &str,
        options: &ListOptions,
    ) -> impl Future<Output = Result<Vec<Entry>, Error>> + Send {
        let _ = (dir, options);
        async { Err(Error::unsupported("list")) }
    }

    /// Search `roots` for `query`, adding what is found to `scan`.
    ///
    /// `scan` is shared by every backend a request reaches, so the result limit and the
    /// running totals hold across all of them. The default resolves each root with
    /// [`stat`](Self::stat), lists each directory recursively with [`list`](Self::list),
    /// reads every file that the root's glob and the query's include and exclude globs
    /// admit (skipping [unsearchable](Entry::unsearchable) entries), and matches the text
    /// with [`Query::scan_text`]. That is a [`read`](Self::read) of every candidate file,
    /// which costs little in memory and a great deal over a network; a remote backend
    /// should override it and search next to the files.
    fn search(
        &self,
        roots: &[SearchRoot],
        query: &Query,
        scan: &mut Scan,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        search::by_reading(self, roots, query, scan)
    }
}

/// A glob a request wrote after a path (`**/*.rs` in `src/**/*.rs`), compiled.
///
/// It matches paths relative to the path it was written after, `/`-separated. A `*` does
/// not cross a `/`, so `*.rs` is the files directly there and `**/*.rs` every one below.
#[derive(Debug, Clone)]
pub struct Glob {
    source: String,
    matcher: GlobMatcher,
}

impl Glob {
    /// `globset` rather than `glob`: the latter has no brace alternation at all, so it
    /// compiled `{a,b}` without complaint and then matched nothing.
    pub(crate) fn new(pattern: &str) -> anyhow::Result<Self> {
        let matcher = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| anyhow!("invalid glob pattern {pattern:?}: {e}"))?
            .compile_matcher();
        Ok(Self {
            source: pattern.into(),
            matcher,
        })
    }

    /// The glob as the request wrote it.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether `relative`, a path relative to the one the glob was written after, matches.
    pub fn is_match(&self, relative: &str) -> bool {
        self.matcher.is_match(relative)
    }

    pub(crate) fn is_match_path(&self, relative: &Path) -> bool {
        self.matcher.is_match(relative)
    }
}

/// Why a backend operation did not succeed.
///
/// The variants other than [`Other`](Self::Other) are the outcomes a tool branches on.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Nothing is at the path. `detail`, when present, is the backend's own account of
    /// the miss, and a tool shows it instead of its generic "does not exist". Built with
    /// [`Error::not_found`] or [`Error::not_found_with`].
    #[non_exhaustive]
    NotFound { detail: Option<String> },

    /// The backend does not implement `operation` (`"list"`, say). Built with
    /// [`Error::unsupported`].
    #[non_exhaustive]
    Unsupported { operation: &'static str },

    /// Anything else, reported to the caller as its message.
    Other(anyhow::Error),
}

impl Error {
    /// [`NotFound`](Self::NotFound), described by the tool's own wording.
    pub fn not_found() -> Self {
        Self::NotFound { detail: None }
    }

    /// [`NotFound`](Self::NotFound), described by `detail`: for example the names that
    /// do exist, so a caller can recover from a mistyped one.
    pub fn not_found_with(detail: impl Into<String>) -> Self {
        Self::NotFound {
            detail: Some(detail.into()),
        }
    }

    /// [`Unsupported`](Self::Unsupported): this backend does not do `operation`.
    pub fn unsupported(operation: &'static str) -> Self {
        Self::Unsupported { operation }
    }

    /// An [`Other`](Self::Other) error carrying `message`.
    pub fn message(message: impl fmt::Display + fmt::Debug + Send + Sync + 'static) -> Self {
        Self::Other(anyhow::Error::msg(message))
    }

    /// The error as a tool reports it. An `Other` is returned as it was built, so its
    /// context chain reads exactly as the backend wrote it.
    pub(crate) fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Other(error) => error,
            error => anyhow::Error::new(error),
        }
    }
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { detail: None } => f.write_str("not found"),
            Self::NotFound {
                detail: Some(detail),
            } => f.write_str(detail),
            Self::Unsupported { operation } => write!(f, "{operation} is not supported"),
            Self::Other(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound { .. } | Self::Unsupported { .. } => None,
            Self::Other(error) => error.source(),
        }
    }
}

/// What [`Backend::stat`] found at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stat {
    pub kind: Kind,
}

impl Stat {
    pub fn new(kind: Kind) -> Self {
        Self { kind }
    }

    pub fn file() -> Self {
        Self::new(Kind::File)
    }

    pub fn directory() -> Self {
        Self::new(Kind::Directory)
    }
}

/// The kind of thing at a path, or of an [`Entry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    File,
    Directory,
    /// Neither a file nor a directory. On the local filesystem: a socket, FIFO or device,
    /// or in a listing (which does not follow links) a symlink.
    Other,
}

/// What [`Backend::read`] returned.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Fetched {
    /// The whole text at the path.
    pub contents: String,
}

impl Fetched {
    pub fn new(contents: impl Into<String>) -> Self {
        Self {
            contents: contents.into(),
        }
    }
}
