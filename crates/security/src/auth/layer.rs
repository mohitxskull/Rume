//! Tower middleware layers for authentication and authorization enforcement.

use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response};
use axum::response::IntoResponse;
use tower::{Layer, Service};

use crate::auth::identity::AuthUser;
use crate::auth::policy::Policy;
use crate::auth::schemes::AuthenticationScheme;
use rume_foundation::error::AppError;

/// Middleware layer that executes authentication schemes and injects [`AuthUser`] into request extensions.
#[derive(Clone)]
pub struct AuthLayer {
    schemes: Vec<Arc<dyn AuthenticationScheme>>,
    require_auth: bool,
}

impl AuthLayer {
    /// Creates a new authentication layer that optionally authenticates requests.
    pub fn optional() -> Self {
        Self {
            schemes: Vec::new(),
            require_auth: false,
        }
    }

    /// Creates a new authentication layer that rejects unauthenticated requests with 401 Unauthorized.
    pub fn required() -> Self {
        Self {
            schemes: Vec::new(),
            require_auth: true,
        }
    }

    /// Adds an authentication scheme to the pipeline.
    pub fn scheme(mut self, scheme: impl AuthenticationScheme) -> Self {
        self.schemes.push(Arc::new(scheme));
        self
    }
}

impl<S> Layer<S> for AuthLayer {
    type Service = AuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthService {
            inner,
            schemes: self.schemes.clone(),
            require_auth: self.require_auth,
        }
    }
}

/// Tower service for request authentication.
#[derive(Clone)]
pub struct AuthService<S> {
    inner: S,
    schemes: Vec<Arc<dyn AuthenticationScheme>>,
    require_auth: bool,
}

impl<S> Service<Request<Body>> for AuthService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let schemes = self.schemes.clone();
        let require_auth = self.require_auth;
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let (parts, body) = req.into_parts();
            let mut identified_user: Option<AuthUser> = None;

            for scheme in schemes {
                match scheme.authenticate(&parts).await {
                    Ok(Some(user)) => {
                        identified_user = Some(user);
                        break;
                    }
                    Ok(None) => continue,
                    Err(err) => {
                        let app_err = AppError::from(err);
                        return Ok(app_err.into_response());
                    }
                }
            }

            if identified_user.is_none() && require_auth {
                return Ok(AppError::Unauthorized.into_response());
            }

            let mut req = Request::from_parts(parts, body);
            if let Some(user) = identified_user {
                let mut identity = req
                    .extensions_mut()
                    .remove::<rume_foundation::identity::RequestIdentity>()
                    .unwrap_or_default();
                identity.set_user(rume_foundation::identity::UserId::new(user.id.as_str()).ok());
                let user_tenant = user
                    .tenant_id
                    .as_deref()
                    .or_else(|| user.metadata.get("tenant_id").map(String::as_str))
                    .or_else(|| user.metadata.get("organization_id").map(String::as_str));
                identity.set_user_tenant(
                    user_tenant.and_then(|tid| rume_foundation::identity::TenantId::new(tid).ok()),
                );
                req.extensions_mut().insert(identity);
                req.extensions_mut().insert(user);
            }

            inner.call(req).await
        })
    }
}

/// Trait for extracting a policy resource from an HTTP request.
pub trait PolicyResource: Sized + 'static {
    /// Returns whether `user` may access this resource under `policy`.
    fn is_authorized<P: Policy<AuthUser, Self>>(
        policy: &P,
        user: &AuthUser,
        req: &Request<Body>,
    ) -> bool;
}

impl PolicyResource for () {
    fn is_authorized<P: Policy<AuthUser, ()>>(
        policy: &P,
        user: &AuthUser,
        _req: &Request<Body>,
    ) -> bool {
        policy.is_authorized(user, &())
    }
}

impl PolicyResource for axum::http::request::Parts {
    fn is_authorized<P: Policy<AuthUser, axum::http::request::Parts>>(
        policy: &P,
        user: &AuthUser,
        req: &Request<Body>,
    ) -> bool {
        let mut dummy = Request::builder()
            .method(req.method().clone())
            .uri(req.uri().clone())
            .version(req.version());
        if let Some(headers_mut) = dummy.headers_mut() {
            *headers_mut = req.headers().clone();
        }
        if let Some(exts_mut) = dummy.extensions_mut() {
            *exts_mut = req.extensions().clone();
        }
        // Why: rebuilding the request can only fail on an invalid method/URI/version that
        // already came from a live request; fail closed instead of panicking if it does.
        let Ok(dummy) = dummy.body(()) else {
            tracing::error!("failed to rebuild request parts for policy evaluation");
            return false;
        };
        let (parts, _) = dummy.into_parts();
        policy.is_authorized(user, &parts)
    }
}

/// Resource wrapper indicating the resource should be extracted from request extensions.
#[derive(Debug, Clone)]
pub struct FromExtension<T>(pub T);

impl<T: Clone + Send + Sync + 'static> PolicyResource for FromExtension<T> {
    fn is_authorized<P: Policy<AuthUser, FromExtension<T>>>(
        policy: &P,
        user: &AuthUser,
        req: &Request<Body>,
    ) -> bool {
        if let Some(resource) = req.extensions().get::<T>() {
            policy.is_authorized(user, &FromExtension(resource.clone()))
        } else {
            false
        }
    }
}

/// Middleware layer that enforces an authorization policy on incoming requests.
#[derive(Clone)]
pub struct PolicyLayer<P, R = ()> {
    policy: P,
    _phantom: std::marker::PhantomData<fn() -> R>,
}

impl<P> PolicyLayer<P, ()> {
    /// Creates a new policy layer for the specified policy.
    pub fn new(policy: P) -> Self {
        Self {
            policy,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<P, R> PolicyLayer<P, R> {
    /// Creates a new policy layer for a policy requiring resource `R`.
    pub fn with_resource(policy: P) -> Self {
        Self {
            policy,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<P> PolicyLayer<P, axum::http::request::Parts> {
    /// Creates a new policy layer evaluating request [`axum::http::request::Parts`].
    pub fn with_parts(policy: P) -> Self {
        Self {
            policy,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<P, T: Clone + Send + Sync + 'static> PolicyLayer<P, FromExtension<T>> {
    /// Creates a new policy layer extracting resource `T` from request extensions.
    pub fn from_extension(policy: P) -> Self {
        Self {
            policy,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<S, P: Clone, R: PolicyResource> Layer<S> for PolicyLayer<P, R> {
    type Service = PolicyService<S, P, R>;

    fn layer(&self, inner: S) -> Self::Service {
        PolicyService {
            inner,
            policy: self.policy.clone(),
            _phantom: std::marker::PhantomData,
        }
    }
}

/// Tower service for policy enforcement.
#[derive(Clone)]
pub struct PolicyService<S, P, R = ()> {
    inner: S,
    policy: P,
    _phantom: std::marker::PhantomData<fn() -> R>,
}

impl<S, P, R> Service<Request<Body>> for PolicyService<S, P, R>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    P: Policy<AuthUser, R> + Clone + Send + Sync + 'static,
    R: PolicyResource,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let policy = self.policy.clone();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let Some(user) = req.extensions().get::<AuthUser>() else {
                return Ok(AppError::Unauthorized.into_response());
            };

            if !R::is_authorized(&policy, user, &req) {
                return Ok(AppError::Forbidden.into_response());
            }

            inner.call(req).await
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use tower::{Layer, ServiceExt};

    use super::*;
    use crate::auth::policy::RequireRole;

    #[derive(Clone)]
    struct Widget;

    #[derive(Clone)]
    struct OkService;

    impl Service<Request<Body>> for OkService {
        type Response = Response<Body>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: Request<Body>) -> Self::Future {
            std::future::ready(Ok(Response::new(Body::empty())))
        }
    }

    #[tokio::test]
    async fn policy_layer_rejects_missing_auth_user_with_401() {
        let svc = PolicyLayer::new(RequireRole("admin")).layer(OkService);
        let res = svc
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn policy_layer_rejects_missing_extension_resource_with_403() {
        let svc = PolicyLayer::<_, FromExtension<Widget>>::from_extension(RequireRole("admin"))
            .layer(OkService);
        let mut req = Request::builder().uri("/").body(Body::empty()).unwrap();
        req.extensions_mut()
            .insert(AuthUser::new("u").with_role("admin"));
        let res = svc.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn policy_layer_allows_authorized_request() {
        let svc = PolicyLayer::<_, FromExtension<Widget>>::from_extension(RequireRole("admin"))
            .layer(OkService);
        let mut req = Request::builder().uri("/").body(Body::empty()).unwrap();
        req.extensions_mut()
            .insert(AuthUser::new("u").with_role("admin"));
        req.extensions_mut().insert(Widget);
        let res = svc.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
