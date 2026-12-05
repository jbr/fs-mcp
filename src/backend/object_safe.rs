//! The `dyn`-compatible face of [`Backend`].
//!
//! `Backend`'s methods return `impl Future`, so implementors write plain `async fn`, and a
//! trait like that cannot be a `dyn` object. Every `Backend` is also an
//! `ObjectSafeBackend` through the blanket impl below, which boxes each future, and that
//! is what [`FsTools`](crate::FsTools) stores and routes to.

use super::{Backend, Error, Fetched, Stat};
use std::{fmt, future::Future, pin::Pin};

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) trait ObjectSafeBackend: Send + Sync + 'static {
    fn type_name(&self) -> &'static str;
    fn claims(&self, spec: &str) -> bool;
    fn display(&self, path: &str) -> String;
    #[allow(dead_code)] // first used by `list` and `search`
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Stat, Error>>;
    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Fetched, Error>>;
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
