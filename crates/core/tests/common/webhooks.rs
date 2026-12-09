//! Cross-dialect conformance for `SqlWebhookDeliveryStore`.
//!
//! Runs the same lifecycle (lease claim, completion fencing, lease expiry and
//! takeover, endpoint isolation) against any live [`DatabaseBackend`] so
//! Postgres and MySQL exercise identical behavior in CI.

use std::sync::Arc;
use std::time::Duration;

use rume::persistence::{DatabaseBackend, SqlDialect};
use rume::webhooks::{
    SqlWebhookDeliveryStore, WebhookDeliveryRecord, WebhookDeliveryStatus, WebhookDeliveryStore,
};

/// Applies the webhook schema and exercises the delivery-store lifecycle.
pub async fn run_webhook_delivery_store_conformance<B: DatabaseBackend + Clone>(backend: Arc<B>) {
    let dialect = backend.dialect();
    let store = SqlWebhookDeliveryStore::from_migrated(Arc::clone(&backend))
        .await
        .expect("webhook schema");

    let at = |secs: i64| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0).unwrap();
    // Why: MySQL stores `payload` as JSON and canonicalizes it on read, so keep
    // the payload canonical to make record round-trips comparable field-for-field.
    let record = |id: &str, endpoint: &str, next: i64, created: i64| WebhookDeliveryRecord {
        id: id.to_string(),
        endpoint_id: endpoint.to_string(),
        event_type: "invoice.paid".to_string(),
        payload: "{}".to_string(),
        status: WebhookDeliveryStatus::Pending,
        attempt: 0,
        next_attempt_at: Some(at(next)),
        last_response: None,
        lease_token: None,
        created_at: at(created),
        updated_at: at(created),
    };

    let wh1 = record("wh-1", "ep-a", 900, 1_000);
    let wh2 = record("wh-2", "ep-a", 950, 1_001);
    let future = record("wh-future", "ep-a", 5_000, 1_002);
    let wh_b = record("wh-b", "ep-b", 900, 1_003);
    for item in [wh1.clone(), wh2.clone(), future.clone(), wh_b.clone()] {
        store.upsert(item).await.expect("seed delivery");
    }

    // Get round-trips every persisted field.
    assert_eq!(
        store.get("wh-1").await.expect("get wh-1"),
        Some(wh1.clone())
    );
    assert_eq!(store.get("missing").await.expect("get missing"), None);

    // Endpoint-scoped listing never leaks across endpoints.
    let ep_a: Vec<String> = store
        .list_by_endpoint("ep-a")
        .await
        .expect("list ep-a")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ep_a, vec!["wh-1", "wh-2", "wh-future"]);
    let ep_b: Vec<String> = store
        .list_by_endpoint("ep-b")
        .await
        .expect("list ep-b")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ep_b, vec!["wh-b"]);

    // Only pending records due at or before `now` are listed.
    let due: Vec<String> = store
        .list_due(at(1_000), 10)
        .await
        .expect("list due")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(due, vec!["wh-1", "wh-2", "wh-b"]);

    // Claim leases the two oldest due records and moves them InFlight.
    let claimed = store
        .claim_due(at(1_000), 2, Duration::from_secs(30))
        .await
        .expect("claim due");
    assert_eq!(claimed.len(), 2);
    assert_eq!(claimed[0].id, "wh-1");
    assert_eq!(claimed[1].id, "wh-2");
    // Why read back: SQL claims stamp the lease from the database clock and
    // return the pre-claim row, so only persisted state knows the lease
    // timestamp. The fencing token is the authoritative lease identity.
    let mut leases = Vec::new();
    for item in &claimed {
        assert_eq!(item.status, WebhookDeliveryStatus::InFlight);
        assert!(item.lease_token.is_some(), "claim must stamp a token");
        let persisted = store
            .get(&item.id)
            .await
            .expect("get claimed")
            .expect("claimed row exists");
        assert_eq!(persisted.status, WebhookDeliveryStatus::InFlight);
        leases.push(persisted.next_attempt_at);
    }

    // A live claim is no longer listed as due.
    let due_after_claim: Vec<String> = store
        .list_due(at(1_000), 10)
        .await
        .expect("list due after claim")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(due_after_claim, vec!["wh-b"]);

    // Completing with the matching lease succeeds exactly once.
    let mut done = claimed[1].clone();
    done.status = WebhookDeliveryStatus::Delivered;
    done.attempt = 1;
    done.next_attempt_at = None;
    done.last_response = Some("HTTP 200".into());
    done.updated_at = at(1_005);
    assert!(
        store
            .complete_delivery(done.clone(), leases[1])
            .await
            .expect("complete delivered"),
        "matching lease must finalize the record"
    );
    assert!(
        !store
            .complete_delivery(done, leases[1])
            .await
            .expect("complete delivered again"),
        "a finalized record is no longer InFlight"
    );

    // Expire wh-1's lease directly in storage, then reclaim it.
    let expire_sql = match dialect {
        SqlDialect::Postgres => {
            "UPDATE rume_webhook_deliveries              SET lease_expires_at = TIMESTAMPTZ '1970-01-01 00:00:00+00'              WHERE id = 'wh-1'"
        }
        SqlDialect::MySql => {
            "UPDATE rume_webhook_deliveries              SET lease_expires_at = CAST('1970-01-01 00:00:00.000000' AS DATETIME(6))              WHERE id = 'wh-1'"
        }
        SqlDialect::Sqlite => {
            "UPDATE rume_webhook_deliveries              SET lease_expires_at = '1970-01-01T00:00:00.000000Z'              WHERE id = 'wh-1'"
        }
    };
    backend
        .execute(expire_sql)
        .await
        .expect("expire wh-1 lease");

    let reclaimed = store
        .claim_due(at(1_100), 1, Duration::from_secs(30))
        .await
        .expect("reclaim expired lease");
    assert_eq!(reclaimed.len(), 1);
    let mut reclaimed = reclaimed.into_iter().next().unwrap();
    assert_eq!(reclaimed.id, "wh-1");
    let fresh_lease = store
        .get("wh-1")
        .await
        .expect("get reclaimed")
        .expect("reclaimed row exists")
        .next_attempt_at;
    assert!(reclaimed.lease_token.is_some());

    // The stale worker's old lease can no longer overwrite the reclaimed claim.
    let mut stale = reclaimed.clone();
    // A stale worker still holds the token from before the takeover.
    stale.lease_token = claimed[0].lease_token.clone();
    stale.status = WebhookDeliveryStatus::Pending;
    stale.attempt = 1;
    stale.next_attempt_at = Some(at(1_330));
    stale.last_response = Some("HTTP 500".into());
    assert!(
        !store
            .complete_delivery(stale, leases[0])
            .await
            .expect("stale complete"),
        "a superseded lease must not overwrite the active claim"
    );

    reclaimed.status = WebhookDeliveryStatus::Delivered;
    reclaimed.attempt = 1;
    reclaimed.next_attempt_at = None;
    reclaimed.last_response = Some("HTTP 200".into());
    reclaimed.updated_at = at(1_105);
    assert!(
        store
            .complete_delivery(reclaimed, fresh_lease)
            .await
            .expect("complete reclaimed"),
        "the active lease must finalize the reclaimed record"
    );
    assert_eq!(
        store
            .get("wh-1")
            .await
            .expect("get wh-1 final")
            .expect("wh-1 exists")
            .status,
        WebhookDeliveryStatus::Delivered
    );
}
