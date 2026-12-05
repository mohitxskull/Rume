//! Concurrency limiting and load-shedding middleware.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response};
use axum::response::IntoResponse;
use tower::{Layer, Service};

use crate::resilience::error::ResilienceError;
use rume_foundation::error::AppError;

/// Concurrency limiter restricting in-flight requests and shedding excess load.
#[derive(Debug, Clone)]
pub struct ConcurrencyLimiter {
    max: usize,
    current: Arc<AtomicUsize>,
}

impl ConcurrencyLimiter {
    /// Creates a new concurrency limiter with the specified maximum in-flight requests.
    pub fn new(max: usize) -> Self {
        Self {
            max,
            current: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Attempts to acquire an execution permit.
    pub fn acquire(&self) -> Result<ConcurrencyPermit, ResilienceError> {
        let mut curr = self.current.load(Ordering::Acquire);
        loop {
            if curr >= self.max {
                return Err(ResilienceError::LoadShed {
                    current: curr,
                    max: self.max,
                });
            }
            match self.current.compare_exchange_weak(
                curr,
                curr + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Ok(ConcurrencyPermit {
                        counter: Arc::clone(&self.current),
                    });
                }
                Err(actual) => curr = actual,
            }
        }
    }

    /// Returns the current number of in-flight requests.
    pub fn current(&self) -> usize {
        self.current.load(Ordering::Relaxed)
    }
}

/// Active execution permit that decrements the concurrency counter when dropped.
#[derive(Debug)]
pub struct ConcurrencyPermit {
    counter: Arc<AtomicUsize>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Tower layer for concurrency limiting.
#[derive(Clone)]
pub struct ConcurrencyLimitLayer {
    limiter: ConcurrencyLimiter,
}

impl ConcurrencyLimitLayer {
    /// Creates a new concurrency limit layer.
    pub fn new(max: usize) -> Self {
        Self {
            limiter: ConcurrencyLimiter::new(max),
        }
    }
}

impl<S> Layer<S> for ConcurrencyLimitLayer {
    type Service = ConcurrencyLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ConcurrencyLimitService {
            inner,
            limiter: self.limiter.clone(),
        }
    }
}

/// Tower service for concurrency limiting.
#[derive(Clone)]
pub struct ConcurrencyLimitService<S> {
    inner: S,
    limiter: ConcurrencyLimiter,
}

impl<S> Service<Request<Body>> for ConcurrencyLimitService<S>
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
        let limiter = self.limiter.clone();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let _permit = match limiter.acquire() {
                Ok(permit) => permit,
                Err(err) => {
                    let app_err: AppError = err.into();
                    return Ok(app_err.into_response());
                }
            };

            inner.call(req).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_capacity_sheds_everything() {
        let limiter = ConcurrencyLimiter::new(0);
        assert!(matches!(
            limiter.acquire(),
            Err(ResilienceError::LoadShed { .. })
        ));
        assert_eq!(limiter.current(), 0);
    }

    #[test]
    fn permits_are_released_on_drop() {
        let limiter = ConcurrencyLimiter::new(2);
        let a = limiter.acquire().expect("first");
        let _b = limiter.acquire().expect("second");
        assert!(limiter.acquire().is_err());
        assert_eq!(limiter.current(), 2);

        drop(a);
        assert_eq!(limiter.current(), 1);
        let _c = limiter.acquire().expect("capacity is returned");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_cancelled_request_future_releases_the_permit() {
        #[derive(Clone)]
        struct Pending;

        impl Service<Request<Body>> for Pending {
            type Response = Response<Body>;
            type Error = std::convert::Infallible;
            type Future = std::future::Pending<Result<Self::Response, Self::Error>>;

            fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _req: Request<Body>) -> Self::Future {
                std::future::pending()
            }
        }

        let limiter = ConcurrencyLimiter::new(1);
        let mut svc = ConcurrencyLimitLayer {
            limiter: limiter.clone(),
        }
        .layer(Pending);
        let req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let fut = svc.call(req);

        // Poll once (acquiring the permit), then cancel the request future.
        let res = tokio::time::timeout(std::time::Duration::ZERO, fut).await;
        assert!(res.is_err());
        assert_eq!(
            limiter.current(),
            0,
            "a cancelled request must not leak its permit"
        );
    }
}
