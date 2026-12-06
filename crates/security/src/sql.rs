//! SQL statements owned by `rume-security`.
//!
//! Assets live in `crates/security/sql/<dialect>/`. Statements that
//! `rume-data` still executes (or that a `rume-data` caller shares) are
//! re-exported here so callers have a single SQL path per crate.

pub use rume_data::sql::MYSQL_AUDIT_SCHEMA;
pub use rume_data::sql::PG_AUDIT_SCHEMA;
pub use rume_data::sql::SQLITE_AUDIT_SCHEMA;
pub use rume_data::sql::SQLITE_AUTH_SCHEMA;

/// Count query for total recorded audit logs.
pub const AUDIT_COUNT_SQL: &str = include_str!("../sql/common/audit_count.sql");

/// Load a session by ID in PostgreSQL.
pub const PG_AUTH_SESSION_LOAD: &str = include_str!("../sql/postgres/auth_session_load.sql");

/// Upsert a session in PostgreSQL.
pub const PG_AUTH_SESSION_UPSERT: &str = include_str!("../sql/postgres/auth_session_upsert.sql");

/// Delete a session by ID in PostgreSQL.
pub const PG_AUTH_SESSION_DELETE: &str = include_str!("../sql/postgres/auth_session_delete.sql");

/// Prune expired sessions in PostgreSQL.
pub const PG_AUTH_SESSION_PRUNE_EXPIRED: &str =
    include_str!("../sql/postgres/auth_session_prune_expired.sql");

/// Delete every session for a user in PostgreSQL.
pub const PG_AUTH_SESSION_DELETE_USER: &str =
    include_str!("../sql/postgres/auth_session_delete_user.sql");

/// Insert an API key record in PostgreSQL.
pub const PG_AUTH_API_KEY_INSERT: &str = include_str!("../sql/postgres/auth_api_key_insert.sql");

/// Find an API key by ID in PostgreSQL.
pub const PG_AUTH_API_KEY_FIND_BY_ID: &str =
    include_str!("../sql/postgres/auth_api_key_find_by_id.sql");

/// Find API keys by lookup prefix in PostgreSQL.
pub const PG_AUTH_API_KEY_FIND_BY_PREFIX: &str =
    include_str!("../sql/postgres/auth_api_key_find_by_prefix.sql");

/// List API keys for a user in PostgreSQL.
pub const PG_AUTH_API_KEY_LIST_FOR_USER: &str =
    include_str!("../sql/postgres/auth_api_key_list_for_user.sql");

/// Revoke an API key by ID in PostgreSQL.
pub const PG_AUTH_API_KEY_REVOKE: &str = include_str!("../sql/postgres/auth_api_key_revoke.sql");

/// Update last-used timestamp for an API key in PostgreSQL.
pub const PG_AUTH_API_KEY_TOUCH_LAST_USED: &str =
    include_str!("../sql/postgres/auth_api_key_touch_last_used.sql");

/// Insert a role in PostgreSQL.
pub const PG_AUTH_ROLE_INSERT: &str = include_str!("../sql/postgres/auth_role_insert.sql");

/// Delete a role in PostgreSQL.
pub const PG_AUTH_ROLE_DELETE: &str = include_str!("../sql/postgres/auth_role_delete.sql");

/// Grant a permission to a role in PostgreSQL.
pub const PG_AUTH_ROLE_GRANT_PERMISSION: &str =
    include_str!("../sql/postgres/auth_role_grant_permission.sql");

/// Revoke a permission from a role in PostgreSQL.
pub const PG_AUTH_ROLE_REVOKE_PERMISSION: &str =
    include_str!("../sql/postgres/auth_role_revoke_permission.sql");

/// Assign a role to a user in PostgreSQL.
pub const PG_AUTH_USER_ROLE_ASSIGN: &str =
    include_str!("../sql/postgres/auth_user_role_assign.sql");

/// Unassign a role from a user in PostgreSQL.
pub const PG_AUTH_USER_ROLE_UNASSIGN: &str =
    include_str!("../sql/postgres/auth_user_role_unassign.sql");

/// List roles assigned to a user in PostgreSQL.
pub const PG_AUTH_USER_ROLES_LIST: &str = include_str!("../sql/postgres/auth_user_roles_list.sql");

/// List effective permissions for a user in PostgreSQL.
pub const PG_AUTH_USER_EFFECTIVE_PERMISSIONS: &str =
    include_str!("../sql/postgres/auth_user_effective_permissions.sql");

/// Upsert a tenant record in PostgreSQL.
pub const PG_AUTH_TENANT_UPSERT: &str = include_str!("../sql/postgres/auth_tenant_upsert.sql");

/// Find an active tenant by ID in PostgreSQL.
pub const PG_AUTH_TENANT_FIND_BY_ID: &str =
    include_str!("../sql/postgres/auth_tenant_find_by_id.sql");

/// Find an active tenant by slug in PostgreSQL.
pub const PG_AUTH_TENANT_FIND_BY_SLUG: &str =
    include_str!("../sql/postgres/auth_tenant_find_by_slug.sql");

/// Deactivate a tenant in PostgreSQL.
pub const PG_AUTH_TENANT_DEACTIVATE: &str =
    include_str!("../sql/postgres/auth_tenant_deactivate.sql");

/// Load a session by ID in MySQL.
pub const MYSQL_AUTH_SESSION_LOAD: &str = include_str!("../sql/mysql/auth_session_load.sql");

/// Upsert a session in MySQL.
pub const MYSQL_AUTH_SESSION_UPSERT: &str = include_str!("../sql/mysql/auth_session_upsert.sql");

/// Delete a session by ID in MySQL.
pub const MYSQL_AUTH_SESSION_DELETE: &str = include_str!("../sql/mysql/auth_session_delete.sql");

/// Prune expired sessions in MySQL.
pub const MYSQL_AUTH_SESSION_PRUNE_EXPIRED: &str =
    include_str!("../sql/mysql/auth_session_prune_expired.sql");

/// Delete every session for a user in MySQL.
pub const MYSQL_AUTH_SESSION_DELETE_USER: &str =
    include_str!("../sql/mysql/auth_session_delete_user.sql");

/// Insert an API key record in MySQL.
pub const MYSQL_AUTH_API_KEY_INSERT: &str = include_str!("../sql/mysql/auth_api_key_insert.sql");

/// Find an API key by ID in MySQL.
pub const MYSQL_AUTH_API_KEY_FIND_BY_ID: &str =
    include_str!("../sql/mysql/auth_api_key_find_by_id.sql");

/// Find API keys by lookup prefix in MySQL.
pub const MYSQL_AUTH_API_KEY_FIND_BY_PREFIX: &str =
    include_str!("../sql/mysql/auth_api_key_find_by_prefix.sql");

/// List API keys for a user in MySQL.
pub const MYSQL_AUTH_API_KEY_LIST_FOR_USER: &str =
    include_str!("../sql/mysql/auth_api_key_list_for_user.sql");

/// Revoke an API key by ID in MySQL.
pub const MYSQL_AUTH_API_KEY_REVOKE: &str = include_str!("../sql/mysql/auth_api_key_revoke.sql");

/// Update last-used timestamp for an API key in MySQL.
pub const MYSQL_AUTH_API_KEY_TOUCH_LAST_USED: &str =
    include_str!("../sql/mysql/auth_api_key_touch_last_used.sql");

/// Insert a role in MySQL.
pub const MYSQL_AUTH_ROLE_INSERT: &str = include_str!("../sql/mysql/auth_role_insert.sql");

/// Delete a role in MySQL.
pub const MYSQL_AUTH_ROLE_DELETE: &str = include_str!("../sql/mysql/auth_role_delete.sql");

/// Grant a permission to a role in MySQL.
pub const MYSQL_AUTH_ROLE_GRANT_PERMISSION: &str =
    include_str!("../sql/mysql/auth_role_grant_permission.sql");

/// Revoke a permission from a role in MySQL.
pub const MYSQL_AUTH_ROLE_REVOKE_PERMISSION: &str =
    include_str!("../sql/mysql/auth_role_revoke_permission.sql");

/// Assign a role to a user in MySQL.
pub const MYSQL_AUTH_USER_ROLE_ASSIGN: &str =
    include_str!("../sql/mysql/auth_user_role_assign.sql");

/// Unassign a role from a user in MySQL.
pub const MYSQL_AUTH_USER_ROLE_UNASSIGN: &str =
    include_str!("../sql/mysql/auth_user_role_unassign.sql");

/// List roles assigned to a user in MySQL.
pub const MYSQL_AUTH_USER_ROLES_LIST: &str = include_str!("../sql/mysql/auth_user_roles_list.sql");

/// List effective permissions for a user in MySQL.
pub const MYSQL_AUTH_USER_EFFECTIVE_PERMISSIONS: &str =
    include_str!("../sql/mysql/auth_user_effective_permissions.sql");

/// Lock an existing tenant row by `id` (`FOR UPDATE`) in MySQL.
pub const MYSQL_AUTH_TENANT_FIND_ID_FOR_UPDATE: &str =
    include_str!("../sql/mysql/auth_tenant_find_id_for_update.sql");

/// Insert a new tenant row in MySQL without `ON DUPLICATE KEY UPDATE`.
pub const MYSQL_AUTH_TENANT_INSERT: &str = include_str!("../sql/mysql/auth_tenant_insert.sql");

/// Update an existing tenant row by `id` in MySQL.
pub const MYSQL_AUTH_TENANT_UPDATE: &str = include_str!("../sql/mysql/auth_tenant_update.sql");

/// Find an active tenant by ID in MySQL.
pub const MYSQL_AUTH_TENANT_FIND_BY_ID: &str =
    include_str!("../sql/mysql/auth_tenant_find_by_id.sql");

/// Find an active tenant by slug in MySQL.
pub const MYSQL_AUTH_TENANT_FIND_BY_SLUG: &str =
    include_str!("../sql/mysql/auth_tenant_find_by_slug.sql");

/// Deactivate a tenant in MySQL.
pub const MYSQL_AUTH_TENANT_DEACTIVATE: &str =
    include_str!("../sql/mysql/auth_tenant_deactivate.sql");

/// Load a session by ID in SQLite.
pub const SQLITE_AUTH_SESSION_LOAD: &str = include_str!("../sql/sqlite/auth_session_load.sql");

/// Upsert a session in SQLite.
pub const SQLITE_AUTH_SESSION_UPSERT: &str = include_str!("../sql/sqlite/auth_session_upsert.sql");

/// Delete a session by ID in SQLite.
pub const SQLITE_AUTH_SESSION_DELETE: &str = include_str!("../sql/sqlite/auth_session_delete.sql");

/// Prune expired sessions in SQLite.
pub const SQLITE_AUTH_SESSION_PRUNE_EXPIRED: &str =
    include_str!("../sql/sqlite/auth_session_prune_expired.sql");

/// Delete every session for a user in SQLite.
pub const SQLITE_AUTH_SESSION_DELETE_USER: &str =
    include_str!("../sql/sqlite/auth_session_delete_user.sql");

/// Insert an API key record in SQLite.
pub const SQLITE_AUTH_API_KEY_INSERT: &str = include_str!("../sql/sqlite/auth_api_key_insert.sql");

/// Find an API key by ID in SQLite.
pub const SQLITE_AUTH_API_KEY_FIND_BY_ID: &str =
    include_str!("../sql/sqlite/auth_api_key_find_by_id.sql");

/// Find API keys by lookup prefix in SQLite.
pub const SQLITE_AUTH_API_KEY_FIND_BY_PREFIX: &str =
    include_str!("../sql/sqlite/auth_api_key_find_by_prefix.sql");

/// List API keys for a user in SQLite.
pub const SQLITE_AUTH_API_KEY_LIST_FOR_USER: &str =
    include_str!("../sql/sqlite/auth_api_key_list_for_user.sql");

/// Revoke an API key by ID in SQLite.
pub const SQLITE_AUTH_API_KEY_REVOKE: &str = include_str!("../sql/sqlite/auth_api_key_revoke.sql");

/// Update last-used timestamp for an API key in SQLite.
pub const SQLITE_AUTH_API_KEY_TOUCH_LAST_USED: &str =
    include_str!("../sql/sqlite/auth_api_key_touch_last_used.sql");

/// Insert a role in SQLite.
pub const SQLITE_AUTH_ROLE_INSERT: &str = include_str!("../sql/sqlite/auth_role_insert.sql");

/// Delete a role in SQLite.
pub const SQLITE_AUTH_ROLE_DELETE: &str = include_str!("../sql/sqlite/auth_role_delete.sql");

/// Grant a permission to a role in SQLite.
pub const SQLITE_AUTH_ROLE_GRANT_PERMISSION: &str =
    include_str!("../sql/sqlite/auth_role_grant_permission.sql");

/// Revoke a permission from a role in SQLite.
pub const SQLITE_AUTH_ROLE_REVOKE_PERMISSION: &str =
    include_str!("../sql/sqlite/auth_role_revoke_permission.sql");

/// Assign a role to a user in SQLite.
pub const SQLITE_AUTH_USER_ROLE_ASSIGN: &str =
    include_str!("../sql/sqlite/auth_user_role_assign.sql");

/// Unassign a role from a user in SQLite.
pub const SQLITE_AUTH_USER_ROLE_UNASSIGN: &str =
    include_str!("../sql/sqlite/auth_user_role_unassign.sql");

/// List roles assigned to a user in SQLite.
pub const SQLITE_AUTH_USER_ROLES_LIST: &str =
    include_str!("../sql/sqlite/auth_user_roles_list.sql");

/// List effective permissions for a user in SQLite.
pub const SQLITE_AUTH_USER_EFFECTIVE_PERMISSIONS: &str =
    include_str!("../sql/sqlite/auth_user_effective_permissions.sql");

/// Upsert a tenant record in SQLite.
pub const SQLITE_AUTH_TENANT_UPSERT: &str = include_str!("../sql/sqlite/auth_tenant_upsert.sql");

/// Find an active tenant by ID in SQLite.
pub const SQLITE_AUTH_TENANT_FIND_BY_ID: &str =
    include_str!("../sql/sqlite/auth_tenant_find_by_id.sql");

/// Find an active tenant by slug in SQLite.
pub const SQLITE_AUTH_TENANT_FIND_BY_SLUG: &str =
    include_str!("../sql/sqlite/auth_tenant_find_by_slug.sql");

/// Deactivate a tenant in SQLite.
pub const SQLITE_AUTH_TENANT_DEACTIVATE: &str =
    include_str!("../sql/sqlite/auth_tenant_deactivate.sql");

/// Schema DDL for `rume_feature_flags` in SQLite.
pub const SQLITE_FEATURE_FLAGS_SCHEMA: &str =
    include_str!("../sql/sqlite/feature_flags_schema.sql");

/// Schema DDL for `rume_feature_flags` in PostgreSQL.
pub const PG_FEATURE_FLAGS_SCHEMA: &str = include_str!("../sql/postgres/feature_flags_schema.sql");

/// Schema DDL for `rume_feature_flags` in MySQL.
pub const MYSQL_FEATURE_FLAGS_SCHEMA: &str = include_str!("../sql/mysql/feature_flags_schema.sql");

/// Upsert a feature flag in SQLite.
pub const SQLITE_FEATURE_FLAGS_UPSERT: &str =
    include_str!("../sql/sqlite/feature_flags_upsert.sql");

/// Fetch a feature flag by composite ID in SQLite.
pub const SQLITE_FEATURE_FLAGS_GET: &str = include_str!("../sql/sqlite/feature_flags_get.sql");

/// List tenant-scoped feature flags in SQLite.
pub const SQLITE_FEATURE_FLAGS_LIST_TENANT: &str =
    include_str!("../sql/sqlite/feature_flags_list_tenant.sql");

/// List global feature flags in SQLite.
pub const SQLITE_FEATURE_FLAGS_LIST_GLOBAL: &str =
    include_str!("../sql/sqlite/feature_flags_list_global.sql");

/// Delete a feature flag by composite ID in SQLite.
pub const SQLITE_FEATURE_FLAGS_DELETE: &str =
    include_str!("../sql/sqlite/feature_flags_delete.sql");

/// Upsert a feature flag in PostgreSQL.
pub const PG_FEATURE_FLAGS_UPSERT: &str = include_str!("../sql/postgres/feature_flags_upsert.sql");

/// Fetch a feature flag by composite ID in PostgreSQL.
pub const PG_FEATURE_FLAGS_GET: &str = include_str!("../sql/postgres/feature_flags_get.sql");

/// List tenant-scoped feature flags in PostgreSQL.
pub const PG_FEATURE_FLAGS_LIST_TENANT: &str =
    include_str!("../sql/postgres/feature_flags_list_tenant.sql");

/// List global feature flags in PostgreSQL.
pub const PG_FEATURE_FLAGS_LIST_GLOBAL: &str =
    include_str!("../sql/postgres/feature_flags_list_global.sql");

/// Delete a feature flag by composite ID in PostgreSQL.
pub const PG_FEATURE_FLAGS_DELETE: &str = include_str!("../sql/postgres/feature_flags_delete.sql");

/// Upsert a feature flag in MySQL.
pub const MYSQL_FEATURE_FLAGS_UPSERT: &str = include_str!("../sql/mysql/feature_flags_upsert.sql");

/// Fetch a feature flag by composite ID in MySQL.
pub const MYSQL_FEATURE_FLAGS_GET: &str = include_str!("../sql/mysql/feature_flags_get.sql");

/// List tenant-scoped feature flags in MySQL.
pub const MYSQL_FEATURE_FLAGS_LIST_TENANT: &str =
    include_str!("../sql/mysql/feature_flags_list_tenant.sql");

/// List global feature flags in MySQL.
pub const MYSQL_FEATURE_FLAGS_LIST_GLOBAL: &str =
    include_str!("../sql/mysql/feature_flags_list_global.sql");

/// Delete a feature flag by composite ID in MySQL.
pub const MYSQL_FEATURE_FLAGS_DELETE: &str = include_str!("../sql/mysql/feature_flags_delete.sql");

/// Schema DDL for `rume_usage_counters` in SQLite.
pub const SQLITE_USAGE_METERING_SCHEMA: &str =
    include_str!("../sql/sqlite/usage_metering_schema.sql");

/// Schema DDL for `rume_usage_counters` in PostgreSQL.
pub const PG_USAGE_METERING_SCHEMA: &str =
    include_str!("../sql/postgres/usage_metering_schema.sql");

/// Schema DDL for `rume_usage_counters` in MySQL.
pub const MYSQL_USAGE_METERING_SCHEMA: &str =
    include_str!("../sql/mysql/usage_metering_schema.sql");

/// Increment a usage counter in SQLite.
pub const SQLITE_USAGE_METERING_INCREMENT: &str =
    include_str!("../sql/sqlite/usage_metering_increment.sql");

/// Fetch a usage counter in SQLite.
pub const SQLITE_USAGE_METERING_GET: &str = include_str!("../sql/sqlite/usage_metering_get.sql");

/// List non-zero usage counters in SQLite.
pub const SQLITE_USAGE_METERING_LIST_NONZERO: &str =
    include_str!("../sql/sqlite/usage_metering_list_nonzero.sql");

/// Decrement a usage counter after flush in SQLite.
pub const SQLITE_USAGE_METERING_DECREMENT: &str =
    include_str!("../sql/sqlite/usage_metering_decrement.sql");

/// Insert a staged usage export batch in SQLite.
pub const SQLITE_USAGE_METERING_BATCH_INSERT: &str =
    include_str!("../sql/sqlite/usage_metering_batch_insert.sql");

/// List pending unexported usage export batches in SQLite.
pub const SQLITE_USAGE_METERING_BATCH_LIST_PENDING: &str =
    include_str!("../sql/sqlite/usage_metering_batch_list_pending.sql");

/// Claim a pending usage export batch in SQLite.
pub const SQLITE_USAGE_METERING_BATCH_CLAIM: &str =
    include_str!("../sql/sqlite/usage_metering_batch_claim.sql");

/// Mark a usage export batch as exported in SQLite.
pub const SQLITE_USAGE_METERING_BATCH_MARK_EXPORTED: &str =
    include_str!("../sql/sqlite/usage_metering_batch_mark_exported.sql");

/// Release a usage export batch claim after sink failure in SQLite.
pub const SQLITE_USAGE_METERING_BATCH_RELEASE_CLAIM: &str =
    include_str!("../sql/sqlite/usage_metering_batch_release_claim.sql");

/// Increment a usage counter in PostgreSQL.
pub const PG_USAGE_METERING_INCREMENT: &str =
    include_str!("../sql/postgres/usage_metering_increment.sql");

/// Fetch a usage counter in PostgreSQL.
pub const PG_USAGE_METERING_GET: &str = include_str!("../sql/postgres/usage_metering_get.sql");

/// List non-zero usage counters in PostgreSQL.
pub const PG_USAGE_METERING_LIST_NONZERO: &str =
    include_str!("../sql/postgres/usage_metering_list_nonzero.sql");

/// Decrement a usage counter after flush in PostgreSQL.
pub const PG_USAGE_METERING_DECREMENT: &str =
    include_str!("../sql/postgres/usage_metering_decrement.sql");

/// Insert a staged usage export batch in PostgreSQL.
pub const PG_USAGE_METERING_BATCH_INSERT: &str =
    include_str!("../sql/postgres/usage_metering_batch_insert.sql");

/// List pending unexported usage export batches in PostgreSQL.
pub const PG_USAGE_METERING_BATCH_LIST_PENDING: &str =
    include_str!("../sql/postgres/usage_metering_batch_list_pending.sql");

/// Claim a pending usage export batch in PostgreSQL.
pub const PG_USAGE_METERING_BATCH_CLAIM: &str =
    include_str!("../sql/postgres/usage_metering_batch_claim.sql");

/// Mark a usage export batch as exported in PostgreSQL.
pub const PG_USAGE_METERING_BATCH_MARK_EXPORTED: &str =
    include_str!("../sql/postgres/usage_metering_batch_mark_exported.sql");

/// Release a usage export batch claim after sink failure in PostgreSQL.
pub const PG_USAGE_METERING_BATCH_RELEASE_CLAIM: &str =
    include_str!("../sql/postgres/usage_metering_batch_release_claim.sql");

/// Increment a usage counter in MySQL.
pub const MYSQL_USAGE_METERING_INCREMENT: &str =
    include_str!("../sql/mysql/usage_metering_increment.sql");

/// Fetch a usage counter in MySQL.
pub const MYSQL_USAGE_METERING_GET: &str = include_str!("../sql/mysql/usage_metering_get.sql");

/// List non-zero usage counters in MySQL.
pub const MYSQL_USAGE_METERING_LIST_NONZERO: &str =
    include_str!("../sql/mysql/usage_metering_list_nonzero.sql");

/// Decrement a usage counter after flush in MySQL.
pub const MYSQL_USAGE_METERING_DECREMENT: &str =
    include_str!("../sql/mysql/usage_metering_decrement.sql");

/// Insert a staged usage export batch in MySQL.
pub const MYSQL_USAGE_METERING_BATCH_INSERT: &str =
    include_str!("../sql/mysql/usage_metering_batch_insert.sql");

/// List pending unexported usage export batches in MySQL.
pub const MYSQL_USAGE_METERING_BATCH_LIST_PENDING: &str =
    include_str!("../sql/mysql/usage_metering_batch_list_pending.sql");

/// Claim a pending usage export batch in MySQL.
pub const MYSQL_USAGE_METERING_BATCH_CLAIM: &str =
    include_str!("../sql/mysql/usage_metering_batch_claim.sql");

/// Mark a usage export batch as exported in MySQL.
pub const MYSQL_USAGE_METERING_BATCH_MARK_EXPORTED: &str =
    include_str!("../sql/mysql/usage_metering_batch_mark_exported.sql");

/// Release a usage export batch claim after sink failure in MySQL.
pub const MYSQL_USAGE_METERING_BATCH_RELEASE_CLAIM: &str =
    include_str!("../sql/mysql/usage_metering_batch_release_claim.sql");
