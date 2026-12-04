//! Cached [`TenantResolver`] over a [`TenantStore`].

use std::sync::Arc;

use axum::http::request::Parts;
use serde::{Deserialize, Serialize};

use crate::tenant::error::TenantError;
use crate::tenant::model::Tenant;

use super::{
    BoxFuture, TenantKeyExtractor, TenantResolver, TenantStore, extract_header_key,
    extract_path_prefix_slug, extract_subdomain_slug, normalize_base_domain, normalize_path_prefix,
};

#[derive(Debug, Serialize, Deserialize)]
enum CachedTenantEntry {
    Found(Tenant),
    NotFound,
}

/// DB-backed [`TenantResolver`] with positive/negative caching and explicit invalidation.
#[derive(Debug, Clone)]
pub struct CachedDbTenantResolver<S: TenantStore, C: rume_data::cache::CacheBackend> {
    store: Arc<S>,
    cache: Arc<C>,
    extractor: TenantKeyExtractor,
    positive_ttl: std::time::Duration,
    negative_ttl: std::time::Duration,
}

impl<S: TenantStore, C: rume_data::cache::CacheBackend> CachedDbTenantResolver<S, C> {
    /// Creates a new [`CachedDbTenantResolver`] with default TTLs (300s positive, 30s negative).
    pub fn new(store: Arc<S>, cache: Arc<C>, extractor: TenantKeyExtractor) -> Self {
        Self {
            store,
            cache,
            extractor,
            positive_ttl: std::time::Duration::from_secs(300),
            negative_ttl: std::time::Duration::from_secs(30),
        }
    }

    /// Sets the positive cache TTL.
    pub fn with_positive_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.positive_ttl = ttl;
        self
    }

    /// Sets the negative cache TTL.
    pub fn with_negative_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.negative_ttl = ttl;
        self
    }

    fn cache_key(kind: &str, key: &str) -> String {
        format!("rume:tenant:{kind}:{key}")
    }

    async fn cache_get_entry(
        &self,
        cache_key: &str,
    ) -> Result<Option<CachedTenantEntry>, TenantError> {
        let Some(bytes) = self
            .cache
            .get(cache_key)
            .await
            .map_err(|e| TenantError::Internal(e.to_string()))?
        else {
            return Ok(None);
        };
        let entry = serde_json::from_slice::<CachedTenantEntry>(&bytes)
            .map_err(|e| TenantError::Internal(format!("invalid cached tenant entry: {e}")))?;
        Ok(Some(entry))
    }

    async fn cache_set_entry(
        &self,
        cache_key: &str,
        entry: &CachedTenantEntry,
        ttl: std::time::Duration,
    ) -> Result<(), TenantError> {
        let bytes = serde_json::to_vec(entry).map_err(|e| {
            TenantError::Internal(format!("failed to serialize tenant cache entry: {e}"))
        })?;
        self.cache
            .set(cache_key, bytes, Some(ttl))
            .await
            .map_err(|e| TenantError::Internal(e.to_string()))
    }

    async fn lookup_by_kind(&self, kind: &str, key: &str) -> Result<Option<Tenant>, TenantError> {
        let cache_key = Self::cache_key(kind, key);
        if let Some(entry) = self.cache_get_entry(&cache_key).await? {
            return match entry {
                CachedTenantEntry::Found(t) => Ok(Some(t)),
                CachedTenantEntry::NotFound => Ok(None),
            };
        }

        let db_result = match kind {
            "id" => self.store.find_by_id(key).await?,
            _ => self.store.find_by_slug(key).await?,
        };

        match db_result {
            Some(tenant) => {
                self.cache_set_entry(
                    &cache_key,
                    &CachedTenantEntry::Found(tenant.clone()),
                    self.positive_ttl,
                )
                .await?;
                Ok(Some(tenant))
            }
            None => {
                self.cache_set_entry(&cache_key, &CachedTenantEntry::NotFound, self.negative_ttl)
                    .await?;
                Ok(None)
            }
        }
    }

    /// Invalidates cached entries for `tenant_id` and `slug`.
    pub async fn invalidate(&self, tenant_id: &str, slug: &str) -> Result<(), TenantError> {
        self.cache
            .delete(&Self::cache_key("id", tenant_id))
            .await
            .map_err(|e| TenantError::Internal(e.to_string()))?;
        self.cache
            .delete(&Self::cache_key("slug", slug))
            .await
            .map_err(|e| TenantError::Internal(e.to_string()))?;
        Ok(())
    }
}

impl<S: TenantStore, C: rume_data::cache::CacheBackend + 'static> TenantResolver
    for CachedDbTenantResolver<S, C>
{
    fn resolve<'a>(
        &'a self,
        parts: &'a Parts,
    ) -> BoxFuture<'a, Result<Option<Tenant>, TenantError>> {
        Box::pin(async move {
            match &self.extractor {
                TenantKeyExtractor::Header(header_name) => {
                    let Some(key) = extract_header_key(parts, header_name)? else {
                        return Ok(None);
                    };
                    if let Some(tenant) = self.lookup_by_kind("id", key).await? {
                        return Ok(Some(tenant));
                    }
                    if let Some(tenant) = self.lookup_by_kind("slug", key).await? {
                        return Ok(Some(tenant));
                    }
                    Err(TenantError::TenantNotFound(key.to_string()))
                }
                TenantKeyExtractor::Subdomain(base_domain) => {
                    let base = normalize_base_domain(base_domain);
                    let Some(slug) = extract_subdomain_slug(parts, &base)? else {
                        return Ok(None);
                    };
                    match self.lookup_by_kind("slug", &slug).await? {
                        Some(tenant) => Ok(Some(tenant)),
                        None => Err(TenantError::TenantNotFound(slug)),
                    }
                }
                TenantKeyExtractor::PathPrefix(prefix) => {
                    let normalized = normalize_path_prefix(prefix);
                    let Some(slug) = extract_path_prefix_slug(parts, &normalized)? else {
                        return Ok(None);
                    };
                    match self.lookup_by_kind("slug", &slug).await? {
                        Some(tenant) => Ok(Some(tenant)),
                        None => Err(TenantError::TenantNotFound(slug)),
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::SqlTenantStore;
    use super::*;
    use axum::http::Request;
    #[tokio::test]
    async fn cached_db_tenant_resolver_caches_hits_negative_misses_and_invalidates() {
        use rume_data::cache::backend::{CacheBackend, InMemoryCacheBackend};
        use rume_data::persistence::backend::DatabaseBackend;
        use rume_data::persistence::sqlite::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        backend
            .execute(rume_data::sql::SQLITE_AUTH_SCHEMA)
            .await
            .unwrap();

        let store = Arc::new(SqlTenantStore::new(Arc::clone(&backend)));
        let cache = Arc::new(InMemoryCacheBackend::new());

        let acme = Tenant::new("t-acme", "acme");
        store.upsert(&acme).await.unwrap();

        let resolver = CachedDbTenantResolver::new(
            Arc::clone(&store),
            Arc::clone(&cache),
            TenantKeyExtractor::PathPrefix("/t/".into()),
        );

        // Positive lookup populates cache
        let (parts_ok, _) = Request::builder()
            .uri("/t/acme/dashboard")
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            resolver.resolve(&parts_ok).await.unwrap(),
            Some(acme.clone())
        );
        assert!(cache.exists("rume:tenant:slug:acme").await.unwrap());

        // Deactivate in DB; cached positive entry still resolves until invalidated
        assert!(store.deactivate("t-acme").await.unwrap());
        assert_eq!(resolver.resolve(&parts_ok).await.unwrap(), Some(acme));

        // Explicit invalidation evicts cache; subsequent lookup sees DB deactivation and caches negative miss
        resolver.invalidate("t-acme", "acme").await.unwrap();
        assert!(!cache.exists("rume:tenant:slug:acme").await.unwrap());
        assert!(matches!(
            resolver.resolve(&parts_ok).await.unwrap_err(),
            TenantError::TenantNotFound(s) if s == "acme"
        ));
        assert!(cache.exists("rume:tenant:slug:acme").await.unwrap());

        // Re-upsert in DB; negative cache blocks until invalidated
        let acme_recreated = Tenant::new("t-acme", "acme");
        store.upsert(&acme_recreated).await.unwrap();
        assert!(matches!(
            resolver.resolve(&parts_ok).await.unwrap_err(),
            TenantError::TenantNotFound(_)
        ));
        resolver.invalidate("t-acme", "acme").await.unwrap();
        assert_eq!(
            resolver.resolve(&parts_ok).await.unwrap(),
            Some(acme_recreated)
        );
    }
}
