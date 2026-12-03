//! Request-scoped context passed to view components.

use rume_foundation::RequestId;

use crate::Html;

/// A plain view component: an ordinary function, never a runtime registry entry.
pub type Component = fn(&ViewContext) -> Html;

/// Minimal request context available to views.
///
/// V1 deliberately carries no database pool or service generics: components
/// receive exactly the request identity, tenant, and optional authenticated
/// subject. Richer application state can be layered on in later versions.
///
/// # Examples
///
/// ```
/// use rume_views::ViewContext;
///
/// let ctx = ViewContext::new()
///     .with_request_id("req-1")
///     .with_tenant("acme")
///     .with_subject("user-42");
///
/// assert_eq!(ctx.request_id().map(|id| id.as_str()), Some("req-1"));
/// assert_eq!(ctx.tenant(), Some("acme"));
/// assert_eq!(ctx.subject(), Some("user-42"));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewContext {
    request_id: Option<RequestId>,
    tenant: Option<String>,
    subject: Option<String>,
}

impl ViewContext {
    /// Creates an empty context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the request identifier.
    pub fn with_request_id(mut self, request_id: impl Into<RequestId>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    /// Sets the resolved tenant.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// Sets the authenticated subject, when the request is authenticated.
    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// Returns the request identifier, when one is available.
    pub fn request_id(&self) -> Option<&RequestId> {
        self.request_id.as_ref()
    }

    /// Returns the resolved tenant, when one is available.
    pub fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// Returns the authenticated subject, when one is available.
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::ViewContext;

    #[test]
    fn context_is_empty_by_default() {
        let ctx = ViewContext::new();
        assert!(ctx.request_id().is_none());
        assert!(ctx.tenant().is_none());
        assert!(ctx.subject().is_none());
    }

    #[test]
    fn context_builders_populate_fields() {
        let ctx = ViewContext::new()
            .with_request_id("req-7")
            .with_tenant("tenant-a")
            .with_subject("user-9");

        assert_eq!(ctx.request_id().map(|id| id.as_str()), Some("req-7"));
        assert_eq!(ctx.tenant(), Some("tenant-a"));
        assert_eq!(ctx.subject(), Some("user-9"));
    }
}
