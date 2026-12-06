//! SCIM 2.0 resource storage trait and in-memory implementation.

mod api;
mod error;
mod etag;
mod memory;
mod patch;
mod query;

pub use self::api::ScimStore;
pub use self::error::ScimStoreError;
pub use self::etag::if_match_satisfies;
pub use self::memory::InMemoryScimStore;
pub use self::query::{
    MAX_LIST_COUNT, MAX_MULTI_VALUED, MAX_PATCH_OPERATIONS, ScimListQuery, ScimPatchOp,
    ScimPatchRequest,
};
