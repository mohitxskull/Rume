use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use crate::outbox::{BoxFuture, OutboxError, OutboxMessage, OutboxRepository};

use super::*;

#[derive(Debug)]
struct NoopOutboxRepo;

impl OutboxRepository for NoopOutboxRepo {
    fn save(&self, _msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
        Box::pin(async { Ok(()) })
    }

    fn fetch_pending(
        &self,
        _limit: usize,
    ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn claim_pending_with_lease(
        &self,
        _limit: usize,
        _lease_duration_ms: u64,
    ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn mark_published(
        &self,
        _id: &str,
        _lease_token: &str,
    ) -> BoxFuture<'_, Result<(), OutboxError>> {
        Box::pin(async { Ok(()) })
    }

    fn mark_failed_with_max_retries(
        &self,
        _id: &str,
        _lease_token: &str,
        _error: String,
        _max_retries: u32,
    ) -> BoxFuture<'_, Result<(), OutboxError>> {
        Box::pin(async { Ok(()) })
    }

    fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
        Box::pin(async { Ok(0) })
    }

    fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
        Box::pin(async { Ok(0) })
    }
}

#[tokio::test]
async fn try_drain_before_start_retains_shutdown_signal() {
    let repo = Arc::new(NoopOutboxRepo);
    let relay = OutboxRelay::new(repo, |_msg| async { Ok(()) });

    assert!(relay.try_drain(Duration::from_secs(1)).await.unwrap());

    // Start the sweeper first: both loops observe the latched shutdown and exit.
    let sweeper = relay.start_sweeper(OutboxSweeperConfig::default());
    let handle = relay.start();
    assert!(
        handle.shutdown(Duration::from_secs(2)).await,
        "relay loop started after try_drain must exit immediately"
    );
    tokio::time::timeout(Duration::from_secs(2), sweeper)
        .await
        .expect("sweeper started after try_drain must exit immediately")
        .expect("sweeper task must not panic");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn outbox_relay_publishes_to_message_broker() {
    use crate::broker::{InMemoryBroker, MessageBroker};
    use rume_observability::TraceContext;

    let backend = Arc::new(
        rume_data::persistence::SqliteBackend::in_memory()
            .await
            .expect("sqlite in-memory"),
    );
    backend
        .init_outbox_table()
        .await
        .expect("init outbox table");

    let trace_ctx = TraceContext::generate();
    let msg = OutboxMessage::new("msg-broker-1", "order.created", br#"{"id":1}"#.to_vec())
        .with_trace_context(trace_ctx.to_string());
    backend.save(msg).await.expect("save outbox");

    let broker = Arc::new(InMemoryBroker::new());
    let mut consumer = broker.subscribe("order.created").await.expect("subscribe");

    let relay = OutboxRelay::with_broker(Arc::clone(&backend), broker);
    let poll = relay
        .poll_and_dispatch(10)
        .await
        .expect("poll_and_dispatch");
    assert_eq!(poll.published, 1);

    let delivered = consumer
        .next_message()
        .await
        .expect("next_message")
        .expect("delivered message");
    assert_eq!(delivered.topic, "order.created");
    assert_eq!(delivered.payload, br#"{"id":1}"#);
    let tp = delivered
        .headers
        .get("traceparent")
        .expect("traceparent header");
    assert!(tp.contains(trace_ctx.trace_id()));
}

#[tokio::test(start_paused = true)]
async fn outbox_relay_batch_heartbeat_renews_all_remaining_messages_in_batch() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct RenewalTrackingRepo {
        messages: Mutex<Vec<OutboxMessage>>,
        renewals: Mutex<HashMap<String, usize>>,
    }

    impl OutboxRepository for RenewalTrackingRepo {
        fn save(&self, _msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn fetch_pending(
            &self,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn claim_pending_with_lease(
            &self,
            _limit: usize,
            _lease_duration_ms: u64,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            let batch = std::mem::take(&mut *self.messages.lock().unwrap());
            Box::pin(async move { Ok(batch) })
        }
        fn renew_outbox_lease(
            &self,
            id: &str,
            _lease_token: &str,
            _extension_ms: u64,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            let id = id.to_string();
            Box::pin(async move {
                *self.renewals.lock().unwrap().entry(id).or_insert(0) += 1;
                Ok(())
            })
        }
        fn mark_published(
            &self,
            _id: &str,
            _lease_token: &str,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn mark_failed_with_max_retries(
            &self,
            _id: &str,
            _lease_token: &str,
            _error: String,
            _max_retries: u32,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn recover_expired_claims(
            &self,
            _max_lease_age_secs: u64,
        ) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let make_msg = |id: &str| {
        let mut m = OutboxMessage::new(id, "evt.slow", b"{}".to_vec());
        m.lease_token = Some(format!("tok-{id}"));
        m
    };
    let repo = Arc::new(RenewalTrackingRepo {
        messages: Mutex::new(vec![make_msg("m1"), make_msg("m2"), make_msg("m3")]),
        renewals: Mutex::new(HashMap::new()),
    });

    let repo_for_check = Arc::clone(&repo);
    let seen_queued_renewals = Arc::new(AtomicBool::new(false));
    let seen_flag = Arc::clone(&seen_queued_renewals);
    let relay = OutboxRelay::new(Arc::clone(&repo), move |msg| {
        let id = msg.id.clone();
        let repo = Arc::clone(&repo_for_check);
        let seen_flag = Arc::clone(&seen_flag);
        async move {
            if id == "m1" {
                // Sleep past multiple 50ms heartbeat ticks while m2 and m3 wait in batch.
                tokio::time::sleep(Duration::from_millis(160)).await;
                let renewals = repo.renewals.lock().unwrap();
                if renewals.get("m2").copied().unwrap_or(0) >= 1
                    && renewals.get("m3").copied().unwrap_or(0) >= 1
                {
                    seen_flag.store(true, Ordering::SeqCst);
                }
            }
            Ok(())
        }
    })
    .with_config(OutboxRelayConfig {
        batch_size: 10,
        lease_duration_ms: 0, // clamps hb_interval to 50ms
        poll_interval: Duration::from_millis(50),
        max_retries: 3,
        ..Default::default()
    });

    let res = relay
        .poll_and_dispatch(10)
        .await
        .expect("poll_and_dispatch");
    assert_eq!(res.published, 3);
    assert_eq!(res.failed_transitions, 0);
    assert!(
        seen_queued_renewals.load(Ordering::SeqCst),
        "remaining batch messages m2 and m3 must be heartbeated while m1 is dispatching"
    );
}

#[tokio::test]
async fn broker_dispatcher_captures_scoped_child_span_not_ambient_sync_span() {
    use crate::broker::{InMemoryBroker, MessageBroker};
    use rume_observability::TraceContext;

    let broker = Arc::new(InMemoryBroker::new());
    let mut consumer = broker.subscribe("order.scoped").await.expect("subscribe");
    let dispatcher = broker_dispatcher(broker);

    let ambient_tc = TraceContext::generate();
    let child_tc = TraceContext::generate();
    let msg = OutboxMessage::new("msg-scoped-1", "order.scoped", b"{}".to_vec());

    // Invoke the dispatcher closure while an unrelated ambient OTel context is attached
    // synchronously, then await the returned future inside `child_tc.scope_future(...)`.
    let fut = {
        let _ambient_guard = ambient_tc.to_otel_context().attach();
        dispatcher(&msg)
    };

    let span = tracing::info_span!("outbox.dispatch.test");
    child_tc
        .scope_future(span, fut)
        .await
        .expect("broker dispatch");

    let delivered = consumer
        .next_message()
        .await
        .expect("next_message")
        .expect("delivered");
    let tp = delivered
        .headers
        .get("traceparent")
        .expect("traceparent header");
    assert_eq!(
        tp, &child_tc.traceparent,
        "broker_dispatcher must capture the async scoped span, not the synchronous ambient span"
    );
}

#[tokio::test(start_paused = true)]
async fn outbox_relay_enforces_dispatch_timeout_and_try_drain_uses_tokio_time() {
    use std::sync::Mutex;

    #[derive(Debug)]
    struct TimeoutAndIdleRepo {
        messages: Mutex<Vec<OutboxMessage>>,
        pending_always: AtomicU32,
        poll_calls: AtomicU32,
    }

    impl OutboxRepository for TimeoutAndIdleRepo {
        fn save(&self, _msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn fetch_pending(
            &self,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn claim_pending_with_lease(
            &self,
            _limit: usize,
            _lease_duration_ms: u64,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            self.poll_calls.fetch_add(1, Ordering::SeqCst);
            let batch = std::mem::take(&mut *self.messages.lock().unwrap());
            Box::pin(async move { Ok(batch) })
        }
        fn renew_outbox_lease(
            &self,
            _id: &str,
            _lease_token: &str,
            _extension_ms: u64,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn mark_published(
            &self,
            _id: &str,
            _lease_token: &str,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn mark_failed_with_max_retries(
            &self,
            _id: &str,
            _lease_token: &str,
            _error: String,
            _max_retries: u32,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn recover_expired_claims(
            &self,
            _max_lease_age_secs: u64,
        ) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            let c = self.pending_always.load(Ordering::SeqCst) as usize;
            Box::pin(async move { Ok(c) })
        }
        fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let mut msg = OutboxMessage::new("m-hang", "evt.hang", b"{}".to_vec());
    msg.lease_token = Some("tok-hang".into());
    let repo = Arc::new(TimeoutAndIdleRepo {
        messages: Mutex::new(vec![msg]),
        pending_always: AtomicU32::new(1),
        poll_calls: AtomicU32::new(0),
    });

    let relay = OutboxRelay::new(Arc::clone(&repo), |_msg| async {
        std::future::pending::<Result<(), OutboxError>>().await
    })
    .with_config(OutboxRelayConfig {
        dispatch_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    });

    // Hanging dispatcher must time out and schedule a retry instead of blocking forever.
    let poll = relay.poll_and_dispatch(10).await.expect("poll");
    assert_eq!(poll.published, 0);
    assert_eq!(poll.retried, 1);

    // With 1 unclaimable future-retry row remaining, `try_drain(2s)` must finish via
    // paused tokio time with exponential backoff (far fewer polls than 20ms spinning = 100 polls).
    repo.poll_calls.store(0, Ordering::SeqCst);
    let drained = relay
        .try_drain(Duration::from_secs(2))
        .await
        .expect("drain");
    assert!(!drained);
    let calls = repo.poll_calls.load(Ordering::SeqCst);
    assert!(
        calls < 15,
        "try_drain should back off when no rows are claimable instead of 20ms spinning (got {calls} polls)"
    );
}

#[tokio::test]
async fn outbox_relay_bounds_pre_dispatch_lease_renewal_with_timeout() {
    tokio::time::pause();

    #[derive(Debug)]
    struct HangingRenewRepo {
        messages: std::sync::Mutex<Vec<OutboxMessage>>,
    }

    impl OutboxRepository for HangingRenewRepo {
        fn save(&self, _message: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn fetch_pending(
            &self,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn claim_pending_with_lease(
            &self,
            _limit: usize,
            _lease_duration_ms: u64,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            let msgs = std::mem::take(&mut *self.messages.lock().unwrap());
            Box::pin(async move { Ok(msgs) })
        }
        fn renew_outbox_lease(
            &self,
            _id: &str,
            _lease_token: &str,
            _extension_ms: u64,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            // Hang forever to verify pre-dispatch renewal is bounded by `renew_timeout` (`P2-13`).
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(())
            })
        }
        fn mark_published(
            &self,
            _id: &str,
            _lease_token: &str,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn mark_failed_with_max_retries(
            &self,
            _id: &str,
            _lease_token: &str,
            _error: String,
            _max_retries: u32,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn recover_expired_claims(
            &self,
            _max_lease_age_secs: u64,
        ) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let mut msg = OutboxMessage::new("m-renew-hang", "evt.hang", b"{}".to_vec());
    msg.lease_token = Some("tok-1".into());
    let repo = Arc::new(HangingRenewRepo {
        messages: std::sync::Mutex::new(vec![msg]),
    });
    let dispatched = Arc::new(AtomicU32::new(0));
    let dispatched_clone = Arc::clone(&dispatched);

    let relay = OutboxRelay::new(repo, move |_msg| {
        let d = Arc::clone(&dispatched_clone);
        async move {
            d.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });

    let poll = relay
        .poll_and_dispatch(10)
        .await
        .expect("poll must not hang");
    assert_eq!(poll.published, 0);
    assert_eq!(poll.failed_transitions, 1);
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn finalized_flag_suppresses_spurious_lease_loss_from_late_heartbeat_error() {
    use tokio::sync::Notify;

    #[derive(Debug)]
    struct LateHeartbeatErrorRepo {
        messages: std::sync::Mutex<Vec<OutboxMessage>>,
        renew_calls: AtomicU32,
        hb_started: Arc<Notify>,
        hb_release: Arc<Notify>,
    }

    impl OutboxRepository for LateHeartbeatErrorRepo {
        fn save(&self, _message: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn fetch_pending(
            &self,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn claim_pending_with_lease(
            &self,
            _batch_size: usize,
            _lease_duration_ms: u64,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            let msgs = std::mem::take(&mut *self.messages.lock().unwrap());
            Box::pin(async move { Ok(msgs) })
        }
        fn renew_outbox_lease(
            &self,
            _message_id: &str,
            _lease_token: &str,
            _lease_duration_ms: u64,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            let call = self.renew_calls.fetch_add(1, Ordering::SeqCst);
            let started = Arc::clone(&self.hb_started);
            let release = Arc::clone(&self.hb_release);
            Box::pin(async move {
                if call == 0 {
                    // Pre-dispatch renewal succeeds.
                    Ok(())
                } else {
                    // In-flight heartbeat tick blocks until after finalization, then fails
                    // as if `mark_published` already cleared the lease token.
                    started.notify_one();
                    release.notified().await;
                    Err(OutboxError::Repository("lease already cleared".into()))
                }
            })
        }
        fn mark_published(
            &self,
            _message_id: &str,
            _lease_token: &str,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            self.hb_release.notify_one();
            Box::pin(async { Ok(()) })
        }
        fn mark_failed(
            &self,
            _message_id: &str,
            _lease_token: &str,
            _error: String,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn mark_failed_with_max_retries(
            &self,
            _message_id: &str,
            _lease_token: &str,
            _error: String,
            _max_retries: u32,
        ) -> BoxFuture<'_, Result<(), OutboxError>> {
            Box::pin(async { Ok(()) })
        }
        fn recover_expired_claims(
            &self,
            _max_lease_age_secs: u64,
        ) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
        fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let hb_started = Arc::new(Notify::new());
    let hb_release = Arc::new(Notify::new());
    let mut msg = OutboxMessage::new("m-late-hb", "evt.late", b"{}".to_vec());
    msg.lease_token = Some("tok-1".into());
    let repo = Arc::new(LateHeartbeatErrorRepo {
        messages: std::sync::Mutex::new(vec![msg]),
        renew_calls: AtomicU32::new(0),
        hb_started: Arc::clone(&hb_started),
        hb_release: Arc::clone(&hb_release),
    });

    let hb_started_disp = Arc::clone(&hb_started);
    let relay = OutboxRelay::new(repo, move |_msg| {
        let started = Arc::clone(&hb_started_disp);
        async move {
            // Wait until the background heartbeat tick is in-flight before completing dispatch.
            let _ = tokio::time::timeout(Duration::from_secs(2), started.notified()).await;
            Ok(())
        }
    })
    .with_config(OutboxRelayConfig {
        lease_duration_ms: 1,
        ..Default::default()
    });

    let poll = relay
        .poll_and_dispatch(10)
        .await
        .expect("poll must succeed");
    assert_eq!(poll.published, 1);
    assert_eq!(poll.failed_transitions, 0);
}

#[tokio::test]
async fn outbox_relay_handle_shutdown_drains_and_joins_under_one_budget() {
    let repo = Arc::new(NoopOutboxRepo);
    let relay = OutboxRelay::new(repo, |_msg| async { Ok(()) });

    let handle = relay.start_with_interval(Duration::from_millis(10));
    assert!(
        handle.shutdown(Duration::from_secs(1)).await,
        "handle shutdown must drain the empty outbox and join the poll loop"
    );
}

#[tokio::test]
async fn outbox_relay_handle_aborts_the_poll_task_on_timeout() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Paused time: the 20ms budget elapses virtually instead of spinning on
    // the wall clock.
    tokio::time::pause();

    let repo = Arc::new(NoopOutboxRepo);
    let relay = OutboxRelay::new(repo, |_msg| async { Ok(()) });

    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    let task = tokio::spawn(async move {
        struct Mark(Arc<AtomicBool>);
        impl Drop for Mark {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _mark = Mark(flag);
        std::future::pending::<()>().await;
    });
    let handle = OutboxRelayHandle::new(relay, task);

    let outcome = handle.shutdown_outcome(Duration::from_millis(20)).await;
    assert!(
        matches!(outcome, DrainOutcome::TimedOut),
        "a stuck poll loop must report a timeout, got {outcome:?}"
    );
    tokio::task::yield_now().await;
    assert!(
        cancelled.load(Ordering::SeqCst),
        "the detached poll task must be aborted, not leaked"
    );
}

#[tokio::test]
async fn outbox_relay_handle_reports_a_panicked_poll_task_as_failed() {
    let repo = Arc::new(NoopOutboxRepo);
    let relay = OutboxRelay::new(repo, |_msg| async { Ok(()) });

    let task = tokio::spawn(async { panic!("poll loop exploded") });
    let handle = OutboxRelayHandle::new(relay, task);

    let outcome = handle.shutdown_outcome(Duration::from_secs(1)).await;
    assert!(
        matches!(outcome, DrainOutcome::Failed(_)),
        "a panicked poll task must not look drained, got {outcome:?}"
    );
}
