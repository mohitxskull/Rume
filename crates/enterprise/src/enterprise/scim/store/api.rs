use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::super::{ScimGroup, ScimListResponse, ScimUser};
use super::error::ScimStoreError;
use super::query::{ScimListQuery, ScimPatchRequest};

/// Asynchronous SCIM 2.0 User and Group persistence interface.
pub trait ScimStore: Send + Sync {
    /// Creates a user.
    fn create_user(&self, user: ScimUser) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>>;
    /// Fetches a user by ID.
    fn get_user(&self, id: &str) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>>;
    /// Replaces a user, optionally checking its ETag version.
    fn replace_user<'a>(
        &'a self,
        id: &'a str,
        user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Applies a PATCH to a user, optionally checking its ETag version.
    fn patch_user<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Deletes a user, optionally checking its ETag version.
    fn delete_user<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>>;
    /// Lists users matching the query.
    fn list_users(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimUser>, ScimStoreError>>;

    /// Creates a group.
    fn create_group(&self, group: ScimGroup) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>>;
    /// Fetches a group by ID.
    fn get_group(&self, id: &str) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>>;
    /// Replaces a group, optionally checking its ETag version.
    fn replace_group<'a>(
        &'a self,
        id: &'a str,
        group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Applies a PATCH to a group, optionally checking its ETag version.
    fn patch_group<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Deletes a group, optionally checking its ETag version.
    fn delete_group<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>>;
    /// Lists groups matching the query.
    fn list_groups(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimGroup>, ScimStoreError>>;
}

impl<T: ScimStore + ?Sized> ScimStore for Arc<T> {
    fn create_user(&self, user: ScimUser) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>> {
        (**self).create_user(user)
    }
    fn get_user(&self, id: &str) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>> {
        (**self).get_user(id)
    }
    fn replace_user<'a>(
        &'a self,
        id: &'a str,
        user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).replace_user(id, user, expected_version)
    }
    fn patch_user<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).patch_user(id, patch, expected_version)
    }
    fn delete_user<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        (**self).delete_user(id, expected_version)
    }
    fn list_users(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimUser>, ScimStoreError>> {
        (**self).list_users(query)
    }
    fn create_group(&self, group: ScimGroup) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>> {
        (**self).create_group(group)
    }
    fn get_group(&self, id: &str) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>> {
        (**self).get_group(id)
    }
    fn replace_group<'a>(
        &'a self,
        id: &'a str,
        group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).replace_group(id, group, expected_version)
    }
    fn patch_group<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).patch_group(id, patch, expected_version)
    }
    fn delete_group<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        (**self).delete_group(id, expected_version)
    }
    fn list_groups(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimGroup>, ScimStoreError>> {
        (**self).list_groups(query)
    }
}
