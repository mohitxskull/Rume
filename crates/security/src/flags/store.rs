//! Feature flag store trait and in-memory implementation.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::RwLock;

use thiserror::Error;

use super::eval::{EvaluationContext, FeatureFlag, evaluate_flag};

/// Pinned boxed future returned by async [`FeatureFlagStore`] operations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors returned by [`FeatureFlagStore`] implementations.
#[derive(Debug, Error)]
pub enum FlagError {
    /// Underlying storage error.
    #[error("feature flag store error: {0}")]
    Store(String),

    /// JSON serialization/deserialization error for targeting rules.
    #[error("feature flag serialization error: {0}")]
    Serialization(String),

    /// An empty tenant ID was supplied.
    ///
    /// SQL schemas key tenants by `COALESCE(tenant_id, '')`, so `Some("")`
    /// aliases the global flag row instead of naming a tenant.
    #[error("feature flag tenant ID must not be empty; use None for global flags")]
    EmptyTenant,
}

/// Rejects `Some("")`, which SQL storage would alias to the global flag row.
pub(crate) fn validate_flag_tenant(tenant_id: Option<&str>) -> Result<(), FlagError> {
    match tenant_id {
        Some("") => Err(FlagError::EmptyTenant),
        _ => Ok(()),
    }
}

/// Persistent or in-memory feature flag repository and evaluator.
pub trait FeatureFlagStore: Send + Sync + 'static {
    /// Inserts or updates a feature flag.
    fn upsert_flag<'a>(&'a self, flag: FeatureFlag) -> BoxFuture<'a, Result<(), FlagError>>;

    /// Retrieves a flag by `key` and optional `tenant_id` scope.
    fn get_flag<'a>(
        &'a self,
        key: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<FeatureFlag>, FlagError>>;

    /// Lists all flags for `tenant_id` (or global flags when `tenant_id` is `None`).
    fn list_flags<'a>(
        &'a self,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<FeatureFlag>, FlagError>>;

    /// Deletes a flag by `key` and optional `tenant_id`, returning `true` if one was removed.
    fn delete_flag<'a>(
        &'a self,
        key: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, FlagError>>;

    /// Evaluates `key` for `ctx`, checking tenant-scoped override first and
    /// falling back to the global flag. Returns `false` if no flag exists.
    fn evaluate<'a>(
        &'a self,
        key: &'a str,
        ctx: &'a EvaluationContext,
    ) -> BoxFuture<'a, Result<bool, FlagError>>;
}

/// Thread-safe in-memory [`FeatureFlagStore`].
#[derive(Debug, Default)]
pub struct InMemoryFeatureFlags {
    flags: RwLock<HashMap<(Option<String>, String), FeatureFlag>>,
}

impl InMemoryFeatureFlags {
    /// Creates an empty in-memory feature flag store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl FeatureFlagStore for InMemoryFeatureFlags {
    fn upsert_flag<'a>(&'a self, flag: FeatureFlag) -> BoxFuture<'a, Result<(), FlagError>> {
        Box::pin(async move {
            super::store::validate_flag_tenant(flag.tenant_id.as_deref())?;
            let key = (flag.tenant_id.clone(), flag.key.clone());
            self.flags
                .write()
                .map_err(|e| FlagError::Store(format!("lock poisoned: {e}")))?
                .insert(key, flag);
            Ok(())
        })
    }

    fn get_flag<'a>(
        &'a self,
        key: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<FeatureFlag>, FlagError>> {
        Box::pin(async move {
            validate_flag_tenant(tenant_id)?;
            let guard = self
                .flags
                .read()
                .map_err(|e| FlagError::Store(format!("lock poisoned: {e}")))?;
            Ok(guard
                .get(&(tenant_id.map(str::to_string), key.to_string()))
                .cloned())
        })
    }

    fn list_flags<'a>(
        &'a self,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<FeatureFlag>, FlagError>> {
        Box::pin(async move {
            validate_flag_tenant(tenant_id)?;
            let guard = self
                .flags
                .read()
                .map_err(|e| FlagError::Store(format!("lock poisoned: {e}")))?;
            let mut flags: Vec<FeatureFlag> = guard
                .values()
                .filter(|f| f.tenant_id.as_deref() == tenant_id)
                .cloned()
                .collect();
            flags.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(flags)
        })
    }

    fn delete_flag<'a>(
        &'a self,
        key: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, FlagError>> {
        Box::pin(async move {
            validate_flag_tenant(tenant_id)?;
            let mut guard = self
                .flags
                .write()
                .map_err(|e| FlagError::Store(format!("lock poisoned: {e}")))?;
            Ok(guard
                .remove(&(tenant_id.map(str::to_string), key.to_string()))
                .is_some())
        })
    }

    fn evaluate<'a>(
        &'a self,
        key: &'a str,
        ctx: &'a EvaluationContext,
    ) -> BoxFuture<'a, Result<bool, FlagError>> {
        Box::pin(async move {
            validate_flag_tenant(ctx.tenant_id.as_deref())?;
            let guard = self
                .flags
                .read()
                .map_err(|e| FlagError::Store(format!("lock poisoned: {e}")))?;
            if let Some(tid) = ctx.tenant_id.as_deref()
                && let Some(flag) = guard.get(&(Some(tid.to_string()), key.to_string()))
            {
                return Ok(evaluate_flag(flag, ctx));
            }
            if let Some(flag) = guard.get(&(None, key.to_string())) {
                return Ok(evaluate_flag(flag, ctx));
            }
            Ok(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flags::{EvaluationContext, FeatureFlag};

    #[tokio::test]
    async fn in_memory_flags_crud_and_tenant_isolation() {
        let store = InMemoryFeatureFlags::new();
        store
            .upsert_flag(FeatureFlag::new("dark", true))
            .await
            .unwrap();
        store
            .upsert_flag(FeatureFlag::new("dark", false).with_tenant_id("acme"))
            .await
            .unwrap();
        store
            .upsert_flag(FeatureFlag::new("beta", true).with_tenant_id("acme"))
            .await
            .unwrap();

        assert!(store.get_flag("dark", None).await.unwrap().unwrap().enabled);
        assert!(
            !store
                .get_flag("dark", Some("acme"))
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            store
                .get_flag("dark", Some("other"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(store.list_flags(None).await.unwrap().len(), 1);
        assert_eq!(store.list_flags(Some("acme")).await.unwrap().len(), 2);

        assert!(store.delete_flag("dark", Some("acme")).await.unwrap());
        assert!(!store.delete_flag("dark", Some("acme")).await.unwrap());
        assert!(store.get_flag("dark", None).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn in_memory_flags_evaluate_prefers_tenant_then_global() {
        let store = InMemoryFeatureFlags::new();
        store
            .upsert_flag(FeatureFlag::new("checkout", false))
            .await
            .unwrap();
        store
            .upsert_flag(FeatureFlag::new("checkout", true).with_tenant_id("acme"))
            .await
            .unwrap();

        let acme = EvaluationContext::new().with_tenant("acme");
        let other = EvaluationContext::new().with_tenant("other");
        assert!(store.evaluate("checkout", &acme).await.unwrap());
        assert!(!store.evaluate("checkout", &other).await.unwrap());
        assert!(!store.evaluate("missing", &acme).await.unwrap());
    }

    #[tokio::test]
    async fn in_memory_flags_reject_empty_tenant() {
        let store = InMemoryFeatureFlags::new();
        let err = store
            .upsert_flag(FeatureFlag::new("x", true).with_tenant_id(""))
            .await
            .unwrap_err();
        assert!(matches!(err, FlagError::EmptyTenant));
    }
}
