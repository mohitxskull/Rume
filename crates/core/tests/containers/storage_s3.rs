//! Live S3-compatible object storage conformance against MinIO.

#![cfg(feature = "s3")]

use std::time::Duration;

use rume::storage::{
    ObjectKey, ObjectStore, ObjectStoreError, PutObjectOptions, S3Config, S3ObjectStore,
};
use secrecy::SecretString;

use crate::common::containers;

fn store() -> S3ObjectStore {
    let config = containers::s3_test_config();
    S3ObjectStore::new(S3Config {
        endpoint: config.endpoint,
        region: config.region,
        bucket: config.bucket,
        access_key_id: config.access_key_id,
        secret_access_key: SecretString::from(config.secret_access_key),
        // Why: MinIO on `localhost` cannot be addressed as `bucket.localhost`,
        // so every live request must use path-style URLs.
        path_style: true,
        ..Default::default()
    })
    .expect("create S3 object store")
}

/// Builds the store and waits for the bucket initializer to finish.
async fn ready_store() -> S3ObjectStore {
    let store = store();
    let probe = &store;
    let ready = containers::wait_until(Duration::from_secs(30), move || async move {
        probe.list("rume-test").await.is_ok()
    })
    .await;
    assert!(ready, "S3-compatible endpoint never became ready");
    store
}

fn key(prefix: &str, suffix: &str) -> ObjectKey {
    ObjectKey::new(format!("{prefix}/{suffix}")).expect("valid object key")
}

#[tokio::test]
async fn s3_put_get_head_delete_round_trip_and_idempotent_delete() {
    let store = ready_store().await;
    let prefix = format!("rume-test/{}", uuid::Uuid::new_v4().simple());
    let object = key(&prefix, "hello.txt");
    let payload = b"hello from MinIO".to_vec();
    let options = PutObjectOptions {
        content_type: Some("text/plain".to_string()),
    };

    let meta = store
        .put(&object, payload.clone(), options.clone())
        .await
        .expect("put");
    assert_eq!(meta.key, object.as_str());
    assert_eq!(meta.size, payload.len() as u64);
    assert_eq!(meta.content_type.as_deref(), Some("text/plain"));

    assert_eq!(store.get(&object).await.expect("get"), payload);

    let head = store.head(&object).await.expect("head");
    assert_eq!(head.key, object.as_str());
    assert_eq!(head.size, payload.len() as u64);
    assert_eq!(head.content_type.as_deref(), Some("text/plain"));

    store.delete(&object).await.expect("delete");
    assert!(matches!(
        store.get(&object).await,
        Err(ObjectStoreError::NotFound(_))
    ));
    assert!(matches!(
        store.head(&object).await,
        Err(ObjectStoreError::NotFound(_))
    ));
    // Why: S3 DELETE is idempotent; deleting an already-missing key succeeds.
    store.delete(&object).await.expect("idempotent delete");
}

#[tokio::test]
async fn s3_list_paginates_past_one_thousand_objects() {
    let store = ready_store().await;
    let prefix = format!("rume-test/{}/pagination", uuid::Uuid::new_v4().simple());
    // Why 1001: MinIO's ListObjectsV2 page size is 1000, so the store must
    // follow the continuation token at least once to return every object.
    const OBJECTS: usize = 1001;
    for index in 0..OBJECTS {
        store
            .put(
                &key(&prefix, &format!("{index:04}")),
                format!("payload-{index}").into_bytes(),
                PutObjectOptions::default(),
            )
            .await
            .expect("put paginated object");
    }

    let listed = store.list(&prefix).await.expect("list");
    assert_eq!(listed.len(), OBJECTS);
    assert!(listed.iter().all(|meta| meta.key.starts_with(&prefix)));
    assert!(listed.iter().any(|meta| meta.key.ends_with("/0000")));
    assert!(listed.iter().any(|meta| meta.key.ends_with("/1000")));

    let other = format!("{prefix}/does-not-exist");
    assert!(store.list(&other).await.expect("list empty").is_empty());
}

#[tokio::test]
async fn s3_presigned_get_and_put_urls_round_trip() {
    let store = ready_store().await;
    let prefix = format!("rume-test/{}", uuid::Uuid::new_v4().simple());

    let get_key = key(&prefix, "presigned-get.txt");
    store
        .put(
            &get_key,
            b"presigned get payload".to_vec(),
            PutObjectOptions::default(),
        )
        .await
        .expect("put");
    let presigned_get = store.presign_get(&get_key, 300).await.expect("presign get");
    assert_eq!(presigned_get.method, "GET");
    let mut response = ureq::get(&presigned_get.url).call().expect("presigned GET");
    assert_eq!(
        response.body_mut().read_to_vec().expect("GET body"),
        b"presigned get payload"
    );

    let put_key = key(&prefix, "presigned-put.txt");
    let presigned_put = store
        .presign_put(&put_key, 300, PutObjectOptions::default())
        .await
        .expect("presign put");
    assert_eq!(presigned_put.method, "PUT");
    ureq::put(&presigned_put.url)
        .send(b"presigned put payload".as_slice())
        .expect("presigned PUT");
    assert_eq!(
        store.get(&put_key).await.expect("get uploaded object"),
        b"presigned put payload"
    );
}
