//! Body fragments: ready markup or deferred work with a suspense boundary.

use std::fmt;
use std::future::Future;
use std::time::Duration;

use crate::component::{Component, ComponentFuture, ViewError};
use crate::context::ViewContext;
use crate::html::Html;

/// A factory that starts a deferred fragment for a request context.
pub(crate) type FragmentFactory = Box<dyn FnOnce(&ViewContext) -> ComponentFuture + Send + 'static>;

/// A single body fragment.
///
/// A fragment is either ready markup or a deferred computation. Deferred
/// fragments may carry a fallback and a timeout, forming a suspense boundary:
/// when the computation fails or exceeds the timeout, the fallback is emitted
/// and the error is recorded by the stream.
pub struct Fragment {
    pub(crate) kind: FragmentKind,
}

pub(crate) enum FragmentKind {
    Ready(Html),
    Deferred {
        fallback: Html,
        timeout: Option<Duration>,
        factory: FragmentFactory,
    },
}

impl Default for Fragment {
    fn default() -> Self {
        Self::ready(Html::empty())
    }
}

impl fmt::Debug for Fragment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            FragmentKind::Ready(html) => f.debug_tuple("Fragment::Ready").field(html).finish(),
            FragmentKind::Deferred {
                fallback, timeout, ..
            } => f
                .debug_struct("Fragment::Deferred")
                .field("fallback", fallback)
                .field("timeout", timeout)
                .finish_non_exhaustive(),
        }
    }
}

impl Fragment {
    /// Creates an immediately available fragment.
    ///
    /// ```
    /// use rume_views::{Fragment, Html};
    ///
    /// let fragment = Fragment::ready(Html::raw("<p>ready</p>"));
    /// assert_eq!(fragment.fallback().as_str(), "<p>ready</p>");
    /// ```
    pub fn ready(html: impl Into<Html>) -> Self {
        Self {
            kind: FragmentKind::Ready(html.into()),
        }
    }

    /// Creates a deferred fragment from a context-aware async factory.
    ///
    /// The factory runs once when the view starts streaming. Clone anything it
    /// needs out of the context (cloning [`ViewContext`] is cheap).
    /// Creates a deferred fragment from an async render.
    ///
    /// ```
    /// use rume_views::{Fragment, Html, ViewError};
    ///
    /// let fragment = Fragment::deferred(|_ctx| async {
    ///     Ok::<_, ViewError>(Html::raw("<p>later</p>"))
    /// });
    /// assert!(fragment.fallback().is_empty());
    /// ```
    pub fn deferred<F, Fut>(render: F) -> Self
    where
        F: FnOnce(&ViewContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Html, ViewError>> + Send + 'static,
    {
        Self {
            kind: FragmentKind::Deferred {
                fallback: Html::empty(),
                timeout: None,
                factory: Box::new(move |ctx| Box::pin(render(ctx))),
            },
        }
    }

    /// Creates a deferred fragment from an already-built future.
    pub fn future<F>(future: F) -> Self
    where
        F: Future<Output = Result<Html, ViewError>> + Send + 'static,
    {
        Self::deferred(move |_ctx| future)
    }

    /// Creates a suspense boundary: `fallback` is emitted if the future fails
    /// or exceeds its timeout.
    ///
    /// ```
    /// use rume_views::{Fragment, Html, ViewContext, ViewError};
    ///
    /// let fragment = Fragment::suspense(Html::raw("<p>loading</p>"), |_ctx| async {
    ///     Ok::<_, ViewError>(Html::raw("<p>done</p>"))
    /// });
    /// assert_eq!(fragment.fallback().as_str(), "<p>loading</p>");
    /// ```
    pub fn suspense<F, Fut>(fallback: impl Into<Html>, render: F) -> Self
    where
        F: FnOnce(&ViewContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Html, ViewError>> + Send + 'static,
    {
        Self {
            kind: FragmentKind::Deferred {
                fallback: fallback.into(),
                timeout: None,
                factory: Box::new(move |ctx| Box::pin(render(ctx))),
            },
        }
    }

    /// Creates a suspense boundary from an already-built future.
    pub fn suspense_future<F>(fallback: impl Into<Html>, future: F) -> Self
    where
        F: Future<Output = Result<Html, ViewError>> + Send + 'static,
    {
        Self::suspense(fallback, move |_ctx| future)
    }

    /// Creates a deferred fragment from a [`Component`].
    pub fn component<C>(component: C) -> Self
    where
        C: Component + Send + 'static,
        C::Future: 'static,
    {
        Self::deferred(move |ctx| Box::pin(component.render(ctx)))
    }

    /// Sets the per-boundary timeout. Ignored for ready fragments.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if let FragmentKind::Deferred { timeout: slot, .. } = &mut self.kind {
            *slot = Some(timeout);
        }
        self
    }

    /// Returns the markup rendered when the fragment cannot be awaited
    /// (synchronous rendering) or resolves unsuccessfully.
    pub fn fallback(&self) -> Html {
        match &self.kind {
            FragmentKind::Ready(html) => html.clone(),
            FragmentKind::Deferred { fallback, .. } => fallback.clone(),
        }
    }
}

impl From<Html> for Fragment {
    fn from(html: Html) -> Self {
        Self::ready(html)
    }
}

impl From<Result<Html, ViewError>> for Fragment {
    fn from(result: Result<Html, ViewError>) -> Self {
        match result {
            Ok(html) => Self::ready(html),
            Err(error) => Self::failed(error),
        }
    }
}

impl Fragment {
    /// Creates a fragment that immediately resolves to `error`, so the stream
    /// records it and emits an empty fallback.
    fn failed(error: ViewError) -> Self {
        Self::future(async move { Err(error) })
    }
}

#[cfg(test)]
mod tests {
    use super::Fragment;
    use crate::component::ViewError;
    use crate::html::Html;

    #[test]
    fn ready_fragments_render_their_markup_as_fallback() {
        let fragment = Fragment::ready(Html::raw("<p>hi</p>"));
        assert_eq!(fragment.fallback().as_str(), "<p>hi</p>");
    }

    #[test]
    fn deferred_fragments_render_their_fallback_synchronously() {
        let fragment = Fragment::suspense_future(
            Html::raw("<p>loading</p>"),
            std::future::pending::<Result<Html, ViewError>>(),
        );
        assert_eq!(fragment.fallback().as_str(), "<p>loading</p>");
    }
}
