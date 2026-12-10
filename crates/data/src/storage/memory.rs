//! In-memory object storage backend for tests and ephemeral workloads.

use std::collections::BTreeMap;
use std::sync::RwLock;

use sha2::{Digest, Sha256};

use super::{
    BoxFuture, ObjectKey, ObjectMeta, ObjectStore, ObjectStoreError, PresignedUrl, PutObjectOptions,
};

/// Process-local [`ObjectStore`] keeping objects in memory.
#[derive(Debug, Default)]
pub struct InMemoryObjectStore {
    objects: RwLock<BTreeMap<String, (Vec<u8>, ObjectMeta)>>,
}

impl InMemoryObjectStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of stored objects.
    pub fn len(&self) -> usize {
        self.objects.read().map(|o| o.len()).unwrap_or(0)
    }

    /// Returns whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn etag(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn meta(key: &ObjectKey, data: &[u8], content_type: Option<String>) -> ObjectMeta {
    ObjectMeta {
        key: key.as_str().to_owned(),
        size: data.len() as u64,
        content_type,
        etag: Some(etag(data)),
        last_modified_epoch_secs: Some(rume_foundation::time::now().timestamp()),
    }
}

impl ObjectStore for InMemoryObjectStore {
    fn put(
        &self,
        key: &ObjectKey,
        data: Vec<u8>,
        options: PutObjectOptions,
    ) -> BoxFuture<'_, Result<ObjectMeta, ObjectStoreError>> {
        let key = key.clone();
        Box::pin(async move {
            let meta = meta(&key, &data, options.content_type);
            let mut objects = self
                .objects
                .write()
                .map_err(|e| ObjectStoreError::Configuration(format!("poisoned lock: {e}")))?;
            objects.insert(key.as_str().to_owned(), (data, meta.clone()));
            Ok(meta)
        })
    }

    fn get(&self, key: &ObjectKey) -> BoxFuture<'_, Result<Vec<u8>, ObjectStoreError>> {
        let key = key.clone();
        Box::pin(async move {
            let objects = self
                .objects
                .read()
                .map_err(|e| ObjectStoreError::Configuration(format!("poisoned lock: {e}")))?;
            objects
                .get(key.as_str())
                .map(|(data, _)| data.clone())
                .ok_or_else(|| ObjectStoreError::NotFound(key.as_str().to_owned()))
        })
    }

    fn head(&self, key: &ObjectKey) -> BoxFuture<'_, Result<ObjectMeta, ObjectStoreError>> {
        let key = key.clone();
        Box::pin(async move {
            let objects = self
                .objects
                .read()
                .map_err(|e| ObjectStoreError::Configuration(format!("poisoned lock: {e}")))?;
            objects
                .get(key.as_str())
                .map(|(_, meta)| meta.clone())
                .ok_or_else(|| ObjectStoreError::NotFound(key.as_str().to_owned()))
        })
    }

    fn delete(&self, key: &ObjectKey) -> BoxFuture<'_, Result<(), ObjectStoreError>> {
        let key = key.clone();
        Box::pin(async move {
            let mut objects = self
                .objects
                .write()
                .map_err(|e| ObjectStoreError::Configuration(format!("poisoned lock: {e}")))?;
            objects
                .remove(key.as_str())
                .map(|_| ())
                .ok_or_else(|| ObjectStoreError::NotFound(key.as_str().to_owned()))
        })
    }

    fn list(&self, prefix: &str) -> BoxFuture<'_, Result<Vec<ObjectMeta>, ObjectStoreError>> {
        let prefix = prefix.to_owned();
        Box::pin(async move {
            let objects = self
                .objects
                .read()
                .map_err(|e| ObjectStoreError::Configuration(format!("poisoned lock: {e}")))?;
            Ok(objects
                .iter()
                .filter(|(key, _)| key.starts_with(&prefix))
                .map(|(_, (_, meta))| meta.clone())
                .collect())
        })
    }

    fn presign_get(
        &self,
        key: &ObjectKey,
        expires_in_secs: u64,
    ) -> BoxFuture<'_, Result<PresignedUrl, ObjectStoreError>> {
        let key = key.clone();
        Box::pin(async move {
            Ok(PresignedUrl {
                url: format!("memory://{key}?expires={expires_in_secs}"),
                method: "GET",
                expires_in_secs,
            })
        })
    }

    fn presign_put(
        &self,
        key: &ObjectKey,
        expires_in_secs: u64,
        _options: PutObjectOptions,
    ) -> BoxFuture<'_, Result<PresignedUrl, ObjectStoreError>> {
        let key = key.clone();
        Box::pin(async move {
            Ok(PresignedUrl {
                url: format!("memory://{key}?expires={expires_in_secs}"),
                method: "PUT",
                expires_in_secs,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_get_head_list_delete_roundtrip() {
        let store = InMemoryObjectStore::new();
        let key = ObjectKey::new("images/logo.png").expect("key");
        let meta = store
            .put(
                &key,
                b"png".to_vec(),
                PutObjectOptions {
                    content_type: Some("image/png".into()),
                },
            )
            .await
            .expect("put");
        assert_eq!(meta.size, 3);
        assert_eq!(meta.content_type.as_deref(), Some("image/png"));

        assert_eq!(store.get(&key).await.expect("get"), b"png");
        assert_eq!(store.head(&key).await.expect("head").size, 3);
        assert_eq!(store.list("images/").await.expect("list").len(), 1);
        assert!(store.list("other/").await.expect("list").is_empty());

        store.delete(&key).await.expect("delete");
        assert!(matches!(
            store.get(&key).await,
            Err(ObjectStoreError::NotFound(_))
        ));
        assert!(store.is_empty());
    }
}
