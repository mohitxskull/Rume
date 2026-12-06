use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::super::{ScimGroup, ScimListResponse, ScimUser};
use super::error::ScimStoreError;
use super::query::{ScimListQuery, ScimPatchRequest};

/// Asynchronous, tenant-isolated SCIM 2.0 User and Group persistence interface.
///
/// Every method takes the verified `tenant_id` of the caller. Implementations must treat
/// resources belonging to another tenant as if they did not exist (RFC 7644 `404`), never
/// leaking their existence or content.
pub trait ScimStore: Send + Sync {
    /// Creates a user.
    fn create_user<'a>(
        &'a self,
        tenant_id: &'a str,
        user: ScimUser,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Fetches a user by ID.
    fn get_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Replaces a user, optionally checking its ETag version.
    fn replace_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Applies a PATCH to a user, optionally checking its ETag version.
    fn patch_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Deletes a user, optionally checking its ETag version.
    fn delete_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>>;
    /// Lists users matching the query.
    fn list_users<'a>(
        &'a self,
        tenant_id: &'a str,
        query: ScimListQuery,
    ) -> BoxFuture<'a, Result<ScimListResponse<ScimUser>, ScimStoreError>>;

    /// Creates a group.
    fn create_group<'a>(
        &'a self,
        tenant_id: &'a str,
        group: ScimGroup,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Fetches a group by ID.
    fn get_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Replaces a group, optionally checking its ETag version.
    fn replace_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Applies a PATCH to a group, optionally checking its ETag version.
    fn patch_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Deletes a group, optionally checking its ETag version.
    fn delete_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>>;
    /// Lists groups matching the query.
    fn list_groups<'a>(
        &'a self,
        tenant_id: &'a str,
        query: ScimListQuery,
    ) -> BoxFuture<'a, Result<ScimListResponse<ScimGroup>, ScimStoreError>>;
}

impl<T: ScimStore + ?Sized> ScimStore for Arc<T> {
    fn create_user<'a>(
        &'a self,
        tenant_id: &'a str,
        user: ScimUser,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).create_user(tenant_id, user)
    }
    fn get_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).get_user(tenant_id, id)
    }
    fn replace_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).replace_user(tenant_id, id, user, expected_version)
    }
    fn patch_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).patch_user(tenant_id, id, patch, expected_version)
    }
    fn delete_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        (**self).delete_user(tenant_id, id, expected_version)
    }
    fn list_users<'a>(
        &'a self,
        tenant_id: &'a str,
        query: ScimListQuery,
    ) -> BoxFuture<'a, Result<ScimListResponse<ScimUser>, ScimStoreError>> {
        (**self).list_users(tenant_id, query)
    }
    fn create_group<'a>(
        &'a self,
        tenant_id: &'a str,
        group: ScimGroup,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).create_group(tenant_id, group)
    }
    fn get_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).get_group(tenant_id, id)
    }
    fn replace_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).replace_group(tenant_id, id, group, expected_version)
    }
    fn patch_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).patch_group(tenant_id, id, patch, expected_version)
    }
    fn delete_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        (**self).delete_group(tenant_id, id, expected_version)
    }
    fn list_groups<'a>(
        &'a self,
        tenant_id: &'a str,
        query: ScimListQuery,
    ) -> BoxFuture<'a, Result<ScimListResponse<ScimGroup>, ScimStoreError>> {
        (**self).list_groups(tenant_id, query)
    }
}
