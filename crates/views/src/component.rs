//! The component abstraction: synchronous or asynchronous, fallible or not.

use std::fmt;
use std::future::{Future, Ready, ready};
use std::pin::Pin;
use std::time::Duration;

use crate::context::ViewContext;
use crate::html::Html;

/// The boxed future returned when a [`Component`] is rendered into a
/// [`Fragment`](crate::Fragment).
pub type ComponentFuture = Pin<Box<dyn Future<Output = Result<Html, ViewError>> + Send + 'static>>;

/// An error raised while rendering a view fragment.
///
/// Errors are recorded by the streaming renderer and never written into the
/// document: a failing or timed-out boundary renders its fallback instead.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    /// A suspense boundary exceeded its configured timeout.
    #[error("view fragment timed out after {timeout:?}")]
    Timeout {
        /// The timeout that elapsed.
        timeout: Duration,
    },
    /// A component returned an error.
    #[error("view fragment failed")]
    Failed,
}

impl ViewError {
    /// Creates a timeout error.
    pub fn timeout(timeout: Duration) -> Self {
        Self::Timeout { timeout }
    }

    /// Creates a generic fragment failure.
    ///
    /// The message is intentionally fixed: internal details belong in server
    /// logs, never in rendered HTML.
    pub fn failed() -> Self {
        Self::Failed
    }
}

/// A renderable component: synchronous or asynchronous, infallible or fallible.
///
/// Components are ordinary values or functions; there is no runtime registry.
/// Implementations are provided for ready markup ([`Html`]), fallible markup
/// ([`Result<Html, ViewError>`]), boxed futures ([`ComponentFuture`]), and
/// [`AsyncComponent`].
pub trait Component {
    /// The future produced by [`Component::render`].
    type Future: Future<Output = Result<Html, ViewError>> + Send;

    /// Renders this component against `ctx`.
    fn render(self, ctx: &ViewContext) -> Self::Future;
}

impl Component for Html {
    type Future = Ready<Result<Html, ViewError>>;

    fn render(self, _ctx: &ViewContext) -> Self::Future {
        ready(Ok(self))
    }
}

impl Component for Result<Html, ViewError> {
    type Future = Ready<Result<Html, ViewError>>;

    fn render(self, _ctx: &ViewContext) -> Self::Future {
        ready(self)
    }
}

impl Component for ComponentFuture {
    type Future = Self;

    fn render(self, _ctx: &ViewContext) -> Self::Future {
        self
    }
}

/// An asynchronous component: a closure from an owned [`ViewContext`] to a
/// fallible future.
///
/// The context is cheap to clone, so components move it into their future
/// without lifetime gymnastics:
///
/// ```
/// use rume_views::{AsyncComponent, Html, ViewContext, ViewError};
///
/// let component = AsyncComponent::new(|ctx: ViewContext| async move {
///     Ok::<_, ViewError>(Html::raw(format!("<p>{}</p>", ctx.tenant().unwrap_or("none"))))
/// });
/// ```
pub struct AsyncComponent<F>(F);

impl<F> AsyncComponent<F> {
    /// Wraps `render` as an asynchronous component.
    pub fn new(render: F) -> Self {
        Self(render)
    }
}

impl<F> fmt::Debug for AsyncComponent<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AsyncComponent(..)")
    }
}

impl<F, Fut> Component for AsyncComponent<F>
where
    F: FnOnce(ViewContext) -> Fut,
    Fut: Future<Output = Result<Html, ViewError>> + Send + 'static,
{
    type Future = Fut;

    fn render(self, ctx: &ViewContext) -> Self::Future {
        (self.0)(ctx.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{AsyncComponent, Component, ViewError};
    use crate::context::ViewContext;
    use crate::html::Html;

    #[tokio::test]
    async fn ready_components_resolve_to_markup() {
        let ctx = ViewContext::new();
        assert_eq!(
            Html::raw("<p>hi</p>").render(&ctx).await.unwrap().as_str(),
            "<p>hi</p>"
        );
        assert_eq!(
            Ok::<_, ViewError>(Html::raw("<p>ok</p>"))
                .render(&ctx)
                .await
                .unwrap()
                .as_str(),
            "<p>ok</p>"
        );
    }

    #[tokio::test]
    async fn async_components_receive_a_context_clone() {
        let ctx = ViewContext::new().with_tenant("acme");
        let component = AsyncComponent::new(|ctx: ViewContext| async move {
            Ok(Html::raw(format!(
                "<p>{}</p>",
                ctx.tenant().unwrap_or("none")
            )))
        });

        assert_eq!(
            component.render(&ctx).await.unwrap().as_str(),
            "<p>acme</p>"
        );
        // Rendering does not consume the caller's context.
        assert_eq!(ctx.tenant(), Some("acme"));
    }
}
