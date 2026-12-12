//! Cross-dialect conformance for the `rume-security` SQL stores.
//!
//! Runs the same lifecycle against any live [`DatabaseBackend`] so Postgres and
//! MySQL are exercised in CI instead of only SQLite.

use std::collections::BTreeSet;
use std::sync::Arc;

use rume::auth::api_key::{ApiKeyStore, SqlApiKeyStore};
use rume::auth::rbac::{Role, RoleStore, SqlRoleStore};
use rume::auth::session::{Session, SessionStore};
use rume::auth::sql_session::SqlSessionStore;
use rume::flags::{FeatureFlag, FeatureFlagStore, SqlFeatureFlags};
use rume::metering::{SqlUsageMeter, UsageMeter};
use rume::persistence::{DatabaseBackend, Migrator};
use rume::security::{AuditLogger, AuditRecord, AuditStatus, SqlAuditLogger};
use rume::tenant::Tenant;
use rume::tenant::resolver::{SqlTenantStore, TenantStore};
use secrecy::ExposeSecret;

/// Applies every security-store schema and exercises each store's lifecycle.
pub async fn run_security_store_conformance<B: DatabaseBackend + Clone>(backend: Arc<B>) {
    let dialect = backend.dialect();
    Migrator::new()
        .add_migrations(rume::persistence::migration::auth_migrations(dialect))
        .add_migrations(rume::flags::sql::migrations(dialect))
        .add_migrations(rume::security::audit::migrations(dialect))
        .add_migrations(rume::metering::sql::migrations(dialect))
        .run_pending(backend.as_ref())
        .await
        .expect("security store schema");

    role_store_round_trip(Arc::clone(&backend)).await;
    session_store_round_trip(Arc::clone(&backend)).await;
    api_key_store_round_trip(Arc::clone(&backend)).await;
    feature_flag_store_round_trip(Arc::clone(&backend)).await;
    audit_logger_round_trip(Arc::clone(&backend)).await;
    usage_meter_round_trip(Arc::clone(&backend)).await;
    tenant_store_round_trip(Arc::clone(&backend)).await;
}

async fn role_store_round_trip<B: DatabaseBackend>(backend: Arc<B>) {
    let store = SqlRoleStore::new(backend);
    let role = Role {
        id: "conf-role".into(),
        tenant_id: Some("tenant-a".into()),
        name: "admin".into(),
        description: "conformance".into(),
        permissions: vec!["a:read".into()],
    };
    store.create_role(&role).await.expect("create role");
    store
        .assign_role("user-1", Some("tenant-a"), "conf-role")
        .await
        .expect("assign role");
    assert_eq!(
        store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap(),
        BTreeSet::from(["a:read".to_string()])
    );
    store
        .grant_permission("conf-role", "a:write")
        .await
        .expect("grant");
    assert_eq!(
        store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap(),
        BTreeSet::from(["a:read".to_string(), "a:write".to_string()])
    );
    store
        .revoke_permission("conf-role", "a:read")
        .await
        .expect("revoke");
    assert_eq!(
        store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap(),
        BTreeSet::from(["a:write".to_string()])
    );
    store
        .unassign_role("user-1", Some("tenant-a"), "conf-role")
        .await
        .expect("unassign");
    assert!(
        store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.delete_role("conf-role").await.unwrap());
    assert!(!store.delete_role("conf-role").await.unwrap());
}

async fn session_store_round_trip<B: DatabaseBackend>(backend: Arc<B>) {
    let store = SqlSessionStore::new(backend);
    let session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "conf-session",
        "user-1",
        3600,
    );
    store.save(session).await.expect("save session");
    let loaded = store.load("conf-session").await.unwrap().expect("session");
    assert_eq!(loaded.user_id, "user-1");

    let regenerated = store
        .regenerate_id("conf-session")
        .await
        .expect("regenerate");
    assert_ne!(regenerated.id, "conf-session");
    assert!(store.load("conf-session").await.unwrap().is_none());
    assert!(store.load(&regenerated.id).await.unwrap().is_some());

    store
        .destroy(&regenerated.id)
        .await
        .expect("destroy session");
    assert!(store.load(&regenerated.id).await.unwrap().is_none());
}

async fn api_key_store_round_trip<B: DatabaseBackend>(backend: Arc<B>) {
    let store = SqlApiKeyStore::new(backend);
    let issued = store
        .create(
            "user-1",
            Some("tenant-a"),
            "ci-key",
            vec!["read".into()],
            None,
            1_000,
        )
        .await
        .expect("create key");
    assert_eq!(issued.record.user_id, "user-1");

    let verified = store
        .verify_key(issued.plaintext.expose_secret(), 1_000)
        .await
        .unwrap()
        .expect("key verifies");
    assert_eq!(verified.id, issued.record.id);

    let listed = store.list_for_user("user-1").await.unwrap();
    assert_eq!(listed.len(), 1);

    assert!(store.revoke(&issued.record.id, 2_000).await.unwrap());
    assert!(
        store
            .verify_key(issued.plaintext.expose_secret(), 2_000)
            .await
            .unwrap()
            .is_none(),
        "revoked key must not verify"
    );
}

async fn feature_flag_store_round_trip<B: DatabaseBackend>(backend: Arc<B>) {
    let store = SqlFeatureFlags::new(backend);
    store
        .upsert_flag(FeatureFlag::new("conf-beta", true))
        .await
        .expect("upsert flag");

    let flag = store
        .get_flag("conf-beta", None)
        .await
        .unwrap()
        .expect("flag exists");
    assert!(flag.enabled);
    assert_eq!(store.list_flags(None).await.unwrap().len(), 1);

    assert!(store.delete_flag("conf-beta", None).await.unwrap());
    assert!(!store.delete_flag("conf-beta", None).await.unwrap());
}

async fn audit_logger_round_trip<B: DatabaseBackend + Clone>(backend: Arc<B>) {
    let logger = SqlAuditLogger::new((*backend).clone());
    logger
        .record(
            AuditRecord::new(
                rume::now().timestamp_millis().max(0) as u64,
                "auth.login",
                "user",
                AuditStatus::Success,
            )
            .with_actor("user-1")
            .with_target("target-1")
            .with_meta("token", "super-secret"),
        )
        .await
        .expect("record audit entry");
    logger
        .record(AuditRecord::new(
            rume::now().timestamp_millis().max(0) as u64,
            "auth.login",
            "user",
            AuditStatus::Denied,
        ))
        .await
        .expect("record denied audit entry");

    // Read back: the write must be durable and the fields must round-trip.
    assert_eq!(logger.count().await.expect("count"), 2);
    assert_eq!(
        backend
            .query_scalar(
                "SELECT actor_id FROM rume_audit_log WHERE action = 'auth.login' AND status = 'success'"
            )
            .await
            .expect("read actor")
            .as_deref(),
        Some("user-1")
    );
    assert_eq!(
        backend
            .query_scalar("SELECT status FROM rume_audit_log WHERE target_id = 'target-1'")
            .await
            .expect("read status")
            .as_deref(),
        Some("success")
    );
    let metadata = backend
        .query_scalar("SELECT metadata FROM rume_audit_log WHERE target_id = 'target-1'")
        .await
        .expect("read metadata")
        .expect("metadata row");
    assert!(
        metadata.contains("\"token\""),
        "non-secret metadata keys must be preserved: {metadata}"
    );
    assert!(
        metadata.contains("[REDACTED]"),
        "the secret value must be replaced by the redaction marker: {metadata}"
    );
    assert!(
        !metadata.contains("super-secret"),
        "secret metadata must be redacted before storage: {metadata}"
    );
}

async fn usage_meter_round_trip<B: DatabaseBackend>(backend: Arc<B>) {
    let meter = SqlUsageMeter::new(backend);
    meter
        .record_usage("tenant-a", "api_calls", 5)
        .await
        .expect("record usage");
    meter
        .record_usage("tenant-a", "api_calls", 2)
        .await
        .expect("record usage");
    assert_eq!(meter.get_usage("tenant-a", "api_calls").await.unwrap(), 7);
    assert_eq!(meter.get_usage("tenant-b", "api_calls").await.unwrap(), 0);
}

async fn tenant_store_round_trip<B: DatabaseBackend>(backend: Arc<B>) {
    let store = SqlTenantStore::new(backend);
    let tenant = Tenant::new("conf-tenant", "acme");
    store.upsert(&tenant).await.expect("upsert tenant");
    assert_eq!(
        store.find_by_id("conf-tenant").await.unwrap().unwrap().slug,
        "acme"
    );
    assert_eq!(
        store.find_by_slug("acme").await.unwrap().unwrap().id,
        "conf-tenant"
    );
    assert!(store.deactivate("conf-tenant").await.unwrap());
}
