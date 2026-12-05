//! The `dyn`-compatible face of [`Backend`].
//!
//! `Backend`'s methods return `impl Future`, so implementors write plain `async fn`, and a
//! trait like that cannot be a `dyn` object. Every `Backend` is also an
//! `ObjectSafeBackend` through the blanket impl below, which boxes each future, and that
//! is what [`FsTools`](crate::FsTools) stores and routes to.

use super::{Backend, Entry, Error, Fetched, ListOptions, Query, Scan, SearchRoot, Stat};
use std::{fmt, future::Future, pin::Pin};

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) trait ObjectSafeBackend: Send + Sync + 'static {
    fn type_name(&self) -> &'static str;
    fn claims(&self, spec: &str) -> bool;
    fn display(&self, path: &str) -> String;
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Stat, Error>>;
    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Fetched, Error>>;
    fn list<'a>(
        &'a self,
        dir: &'a str,
        options: &'a ListOptions,
    ) -> BoxFuture<'a, Result<Vec<Entry>, Error>>;
    fn search<'a>(
        &'a self,
        roots: &'a [SearchRoot],
        query: &'a Query,
        scan: &'a mut Scan,
    ) -> BoxFuture<'a, Result<(), Error>>;
}

impl<B: Backend> ObjectSafeBackend for B {
    fn type_name(&self) -> &'static str {
        std::any::type_name::<B>()
    }

    fn claims(&self, spec: &str) -> bool {
        Backend::claims(self, spec)
    }

    fn display(&self, path: &str) -> String {
        Backend::display(self, path)
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(Backend::stat(self, path))
    }

    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Fetched, Error>> {
        Box::pin(Backend::read(self, path))
    }

    fn list<'a>(
        &'a self,
        dir: &'a str,
        options: &'a ListOptions,
    ) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(Backend::list(self, dir, options))
    }

    fn search<'a>(
        &'a self,
        roots: &'a [SearchRoot],
        query: &'a Query,
        scan: &'a mut Scan,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(Backend::search(self, roots, query, scan))
    }
}

/// A backend shows as its type name, which is all a debug print of [`FsTools`]'s layers
/// needs to say.
///
/// [`FsTools`]: crate::FsTools
impl fmt::Debug for dyn ObjectSafeBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.type_name())
    }
}
