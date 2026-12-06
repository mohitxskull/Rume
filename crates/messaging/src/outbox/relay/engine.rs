use std::fmt::Debug;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::FutureExt;
use rume_data::coordination::heartbeat::run_cancellable;
use tokio::time::sleep;

use crate::outbox::error::OutboxError;
use crate::outbox::message::OutboxMessage;
use crate::outbox::repository::OutboxRepository;

use super::config::{OutboxRelayConfig, OutboxSweeperConfig};
use super::dispatcher::{CancellableMessageDispatcher, broker_dispatcher};
use super::handle::OutboxRelayHandle;
use super::health::RelayHealthCheck;
use super::result::RelayPollResult;
use super::status::RelayStatus;

/// Background relay that drains pending outbox messages and dispatches them to an external broker or event bus.
pub struct OutboxRelay<R: OutboxRepository> {
    repository: Arc<R>,
    dispatcher: CancellableMessageDispatcher,
    is_stopping: Arc<AtomicBool>,
    config: OutboxRelayConfig,
    consecutive_errors: Arc<AtomicU32>,
    total_errors: Arc<AtomicU64>,
    failed_transitions: Arc<AtomicU64>,
    total_purged: Arc<AtomicU64>,
    last_error: Arc<RwLock<Option<String>>>,
    // Why: `watch::Sender<bool>` latches shutdown state (`false` -> `true`) so
    // `start_sweeper` and `start` cannot miss a shutdown signal sent while
    // `sweep_published` or `poll_and_dispatch` is in-flight.
    shutdown_tx: Arc<tokio::sync::watch::Sender<bool>>,
}

impl<R: OutboxRepository> Clone for OutboxRelay<R> {
    fn clone(&self) -> Self {
        Self {
            repository: Arc::clone(&self.repository),
            dispatcher: Arc::clone(&self.dispatcher),
            is_stopping: Arc::clone(&self.is_stopping),
            config: self.config.clone(),
            consecutive_errors: Arc::clone(&self.consecutive_errors),
            total_errors: Arc::clone(&self.total_errors),
            failed_transitions: Arc::clone(&self.failed_transitions),
            total_purged: Arc::clone(&self.total_purged),
            last_error: Arc::clone(&self.last_error),
            shutdown_tx: Arc::clone(&self.shutdown_tx),
        }
    }
}

impl<R: OutboxRepository> Debug for OutboxRelay<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxRelay")
            .field("is_stopping", &self.is_stopping.load(Ordering::Relaxed))
            .field("status", &self.status())
            .field("config", &self.config)
            .finish()
    }
}

impl<R: OutboxRepository> OutboxRelay<R> {
    /// Creates a new outbox relay with the given repository and message dispatcher closure.
    pub fn new<F, Fut>(repository: Arc<R>, dispatcher: F) -> Self
    where
        F: Fn(&OutboxMessage) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), OutboxError>> + Send + 'static,
    {
        let (shutdown_tx, _rx) = tokio::sync::watch::channel(false);
        Self {
            repository,
            dispatcher: Arc::new(move |msg, _cancel| Box::pin(dispatcher(msg))),
            is_stopping: Arc::new(AtomicBool::new(false)),
            config: OutboxRelayConfig::default(),
            consecutive_errors: Arc::new(AtomicU32::new(0)),
            total_errors: Arc::new(AtomicU64::new(0)),
            failed_transitions: Arc::new(AtomicU64::new(0)),
            total_purged: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(RwLock::new(None)),
            shutdown_tx: Arc::new(shutdown_tx),
        }
    }

    /// Creates a new outbox relay with a cancellable message dispatcher that receives
    /// an `Arc<AtomicBool>` signal set to true if lease ownership is lost during dispatch.
    pub fn new_cancellable<F, Fut>(repository: Arc<R>, dispatcher: F) -> Self
    where
        F: Fn(&OutboxMessage, Arc<AtomicBool>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), OutboxError>> + Send + 'static,
    {
        let (shutdown_tx, _rx) = tokio::sync::watch::channel(false);
        Self {
            repository,
            dispatcher: Arc::new(move |msg, cancel| Box::pin(dispatcher(msg, cancel))),
            is_stopping: Arc::new(AtomicBool::new(false)),
            config: OutboxRelayConfig::default(),
            consecutive_errors: Arc::new(AtomicU32::new(0)),
            total_errors: Arc::new(AtomicU64::new(0)),
            failed_transitions: Arc::new(AtomicU64::new(0)),
            total_purged: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(RwLock::new(None)),
            shutdown_tx: Arc::new(shutdown_tx),
        }
    }

    /// Configures the outbox relay parameters.
    pub fn with_config(mut self, config: OutboxRelayConfig) -> Self {
        self.config = config;
        self
    }

    /// Creates a new outbox relay that publishes claimed outbox messages to `broker`.
    ///
    /// Requires a [`DurableBroker`](crate::broker::DurableBroker): the relay marks a
    /// row published once the broker accepts it, so an at-most-once broker such as
    /// core NATS is not enough.
    pub fn with_broker<B>(repository: Arc<R>, broker: Arc<B>) -> Self
    where
        B: crate::broker::DurableBroker + 'static,
    {
        Self::new(repository, broker_dispatcher(broker))
    }

    /// Claims pending messages atomically and dispatches them in order.
    pub async fn poll_and_dispatch(
        &self,
        batch_size: usize,
    ) -> Result<RelayPollResult, OutboxError> {
        // Automatically reclaim any expired in-flight message leases before polling new items.
        // Propagate errors directly to prevent silent lease stalls or misconfigured repositories.
        self.repository
            .recover_expired_claims_with_max_retries(
                self.config.lease_duration_secs,
                self.config.max_retries,
            )
            .await?;

        let pending = self
            .repository
            .claim_pending_with_lease(batch_size, self.config.lease_duration_secs)
            .await?;
        let mut result = RelayPollResult::default();
        if pending.is_empty() {
            return Ok(result);
        }

        let lease_duration_secs = self.config.lease_duration_secs;
        let renew_extension_secs = lease_duration_secs.max(2);
        let hb_interval = Duration::from_millis((lease_duration_secs * 1000 / 3).clamp(50, 20_000));

        // Why: heartbeat ALL remaining claimed messages in the batch (not just the
        // currently dispatching one) so slow earlier dispatches cannot starve later
        // messages in the same batch into lease expiry and duplicate reclamation.
        let batch_leases: Arc<Vec<Option<(String, String)>>> = Arc::new(
            pending
                .iter()
                .map(|m| m.lease_token.as_ref().map(|t| (m.id.clone(), t.clone())))
                .collect(),
        );
        let lease_lost_flags: Arc<Vec<Arc<AtomicBool>>> = Arc::new(
            (0..pending.len())
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect(),
        );
        // Tracks per-index finalization so an in-flight heartbeat renewal RPC that returns
        // an error after the dispatcher has already finished and begun/completed
        // `mark_published`/`mark_failed` never logs a spurious lease-loss error or trips
        // `hb_lost[idx]` (`RC-12`).
        let finalized_flags: Arc<Vec<AtomicBool>> =
            Arc::new((0..pending.len()).map(|_| AtomicBool::new(false)).collect());
        // Tracks the first index in `pending` not yet processed so subsequent heartbeat ticks
        // skip already-completed prefixes; does not serialize in-flight renewal RPCs (see
        // `finalized_flags` above).
        let batch_cursor = Arc::new(tokio::sync::Mutex::new(0usize));
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        // Why: the cooperative `AtomicBool` only helps dispatchers that poll it; this
        // watch channel lets `run_cancellable` drop a non-cooperative in-flight future
        // as soon as any lease in the batch is lost.
        let (lease_lost_tx, lease_lost_rx) = tokio::sync::watch::channel(false);

        let hb_repo = Arc::clone(&self.repository);
        let hb_leases = Arc::clone(&batch_leases);
        let hb_lost = Arc::clone(&lease_lost_flags);
        let hb_finalized = Arc::clone(&finalized_flags);
        let hb_cursor = Arc::clone(&batch_cursor);
        let hb_lost_tx = lease_lost_tx.clone();
        let renew_timeout = hb_interval.max(Duration::from_secs(1));
        let heartbeat_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(hb_interval);
            interval.tick().await; // first tick immediate
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    _ = interval.tick() => {
                        // Why: snapshot `batch_cursor` and release the lock before awaiting
                        // `renew_outbox_lease` so `N` sequential DB renewals never block message
                        // finalization from advancing `batch_cursor` (`P2-13`).
                        let start_idx = *hb_cursor.lock().await;
                        for idx in start_idx..hb_leases.len() {
                            if hb_finalized[idx].load(Ordering::Acquire)
                                || idx < *hb_cursor.lock().await
                                || hb_lost[idx].load(Ordering::SeqCst)
                            {
                                continue;
                            }
                            if let Some((ref msg_id, ref token)) = hb_leases[idx] {
                                // Why: bound each renewal RPC so a stalled DB cannot hang the
                                // heartbeat task indefinitely (`RC-12`).
                                match tokio::time::timeout(
                                    renew_timeout,
                                    hb_repo.renew_outbox_lease(msg_id, token, renew_extension_secs),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(e)) => {
                                        if !hb_finalized[idx].load(Ordering::Acquire) {
                                            tracing::error!(
                                                message_id = %msg_id,
                                                error = %e,
                                                "Failed to renew outbox lease heartbeat; lease ownership lost during batch dispatch"
                                            );
                                            hb_lost[idx].store(true, Ordering::SeqCst);
                                            hb_lost_tx.send_replace(true);
                                        }
                                    }
                                    Err(_) => {
                                        if !hb_finalized[idx].load(Ordering::Acquire) {
                                            tracing::error!(
                                                message_id = %msg_id,
                                                timeout = ?renew_timeout,
                                                "Timed out renewing outbox lease heartbeat; lease ownership lost during batch dispatch"
                                            );
                                            hb_lost[idx].store(true, Ordering::SeqCst);
                                            hb_lost_tx.send_replace(true);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        // Ensure the heartbeat task (and its Arc<Repository> reference) is aborted immediately
        // if poll_and_dispatch is dropped by an outer drain timeout.
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _hb_guard = AbortOnDrop(heartbeat_handle.abort_handle());

        for (idx, message) in pending.into_iter().enumerate() {
            let token = match message.lease_token.as_deref() {
                Some(t) => t,
                None => {
                    tracing::error!(message_id = %message.id, "Claimed outbox message is missing lease token");
                    finalized_flags[idx].store(true, Ordering::Release);
                    *batch_cursor.lock().await = idx + 1;
                    result.failed_transitions += 1;
                    continue;
                }
            };

            let lease_lost = Arc::clone(&lease_lost_flags[idx]);
            if lease_lost.load(Ordering::SeqCst) {
                tracing::warn!(
                    message_id = %message.id,
                    "Outbox message lease was lost while waiting in batch; skipping dispatch"
                );
                finalized_flags[idx].store(true, Ordering::Release);
                *batch_cursor.lock().await = idx + 1;
                result.failed_transitions += 1;
                continue;
            }

            // Renew the lease before dispatching to refresh it after waiting in batch.
            // Why: bound pre-dispatch lease renewal with `renew_timeout` so a stalled DB
            // cannot wedge `poll_and_dispatch` indefinitely (`P2-13`).
            match tokio::time::timeout(
                renew_timeout,
                self.repository
                    .renew_outbox_lease(&message.id, token, renew_extension_secs),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(
                        message_id = %message.id,
                        error = %e,
                        "Failed to renew outbox message lease before dispatch; lease expired or token mismatch"
                    );
                    lease_lost.store(true, Ordering::SeqCst);
                    lease_lost_tx.send_replace(true);
                    finalized_flags[idx].store(true, Ordering::Release);
                    *batch_cursor.lock().await = idx + 1;
                    result.failed_transitions += 1;
                    continue;
                }
                Err(_) => {
                    tracing::warn!(
                        message_id = %message.id,
                        timeout = ?renew_timeout,
                        "Timed out renewing outbox message lease before dispatch"
                    );
                    lease_lost.store(true, Ordering::SeqCst);
                    lease_lost_tx.send_replace(true);
                    finalized_flags[idx].store(true, Ordering::Release);
                    *batch_cursor.lock().await = idx + 1;
                    result.failed_transitions += 1;
                    continue;
                }
            }

            let cancel_signal = Arc::clone(&lease_lost);
            let fut_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.dispatcher)(&message, cancel_signal)
            }));

            let tc = message
                .trace_context
                .as_deref()
                .and_then(rume_observability::TraceContext::parse_serialized)
                .map(|ctx| ctx.new_child())
                .unwrap_or_else(rume_observability::TraceContext::generate);

            let span = tracing::info_span!(
                "outbox.dispatch",
                message.id = %message.id,
                message.event_type = %message.event_type,
                traceparent = %tc.traceparent,
                tracestate = tc.tracestate.as_deref().unwrap_or(""),
            );

            let dispatch_result = match fut_result {
                Ok(fut) => {
                    let scoped_fut = tc.scope_future(span, fut);
                    let guarded = std::panic::AssertUnwindSafe(scoped_fut).catch_unwind();
                    let cancellable = run_cancellable(guarded, Some(&lease_lost_rx));
                    match self.config.dispatch_timeout {
                        Some(limit) => match tokio::time::timeout(limit, cancellable).await {
                            Ok(Some(Ok(res))) => res,
                            Ok(Some(Err(_))) => {
                                Err(OutboxError::Dispatch("outbox dispatcher panicked".into()))
                            }
                            Ok(None) => Err(OutboxError::Dispatch(
                                "outbox dispatcher cancelled after lease loss".into(),
                            )),
                            Err(_) => Err(OutboxError::Dispatch(format!(
                                "outbox dispatcher timed out after {limit:?}"
                            ))),
                        },
                        None => match cancellable.await {
                            Some(Ok(res)) => res,
                            Some(Err(_)) => {
                                Err(OutboxError::Dispatch("outbox dispatcher panicked".into()))
                            }
                            None => Err(OutboxError::Dispatch(
                                "outbox dispatcher cancelled after lease loss".into(),
                            )),
                        },
                    }
                }
                Err(_) => Err(OutboxError::Dispatch("outbox dispatcher panicked".into())),
            };

            // Mark this index finalized before advancing `batch_cursor` and calling
            // `mark_published`/`mark_failed`, so any already-in-flight heartbeat renewal RPC
            // that observes the cleared lease token does not spuriously trip `lease_lost` (`RC-12`).
            finalized_flags[idx].store(true, Ordering::Release);
            {
                let mut cursor_guard = batch_cursor.lock().await;
                *cursor_guard = idx + 1;
            }

            // If heartbeat failed mid-dispatch, ownership was lost. Propagate this failure
            // to RelayPollResult and skip ack/nack to avoid corrupted state transitions.
            if lease_lost.load(Ordering::SeqCst) {
                tracing::error!(
                    message_id = %message.id,
                    "Outbox message lease was lost during active dispatch; marking as failed transition"
                );
                result.failed_transitions += 1;
                continue;
            }

            match dispatch_result {
                Ok(()) => match self.repository.mark_published(&message.id, token).await {
                    Ok(()) => {
                        result.published += 1;
                    }
                    Err(err) => {
                        tracing::error!(
                            message_id = %message.id,
                            error = %err,
                            "Failed to mark outbox message as published"
                        );
                        result.failed_transitions += 1;
                    }
                },
                Err(err) => {
                    match self
                        .repository
                        .mark_failed_with_max_retries(
                            &message.id,
                            token,
                            err.to_string(),
                            self.config.max_retries,
                        )
                        .await
                    {
                        Ok(()) => {
                            result.retried += 1;
                        }
                        Err(mark_err) => {
                            tracing::error!(
                                message_id = %message.id,
                                error = %mark_err,
                                "Failed to mark outbox message as failed"
                            );
                            result.failed_transitions += 1;
                        }
                    }
                }
            }
        }

        let _ = cancel_tx.send(());
        let _ = heartbeat_handle.await;

        Ok(result)
    }

    /// Returns the current runtime health and error telemetry for this relay.
    pub fn status(&self) -> RelayStatus {
        let consecutive = self.consecutive_errors.load(Ordering::Relaxed);
        let last_err = match self.last_error.read() {
            Ok(guard) => guard.clone(),
            Err(error) => {
                tracing::error!(error = %error, "outbox relay last_error lock poisoned");
                None
            }
        };
        RelayStatus {
            is_stopping: self.is_stopping.load(Ordering::Relaxed),
            consecutive_errors: consecutive,
            total_errors: self.total_errors.load(Ordering::Relaxed),
            failed_transitions: self.failed_transitions.load(Ordering::Relaxed),
            total_purged: self.total_purged.load(Ordering::Relaxed),
            last_error: last_err,
            is_healthy: consecutive < 5,
        }
    }

    /// Explicitly executes a published message sweep pass to prevent unbounded table bloat.
    ///
    /// Purges up to `batch_size` messages with status `published` created at or before `retention_secs` ago.
    /// Returns the count of hard-deleted rows.
    pub async fn sweep_published(
        &self,
        retention_secs: u64,
        batch_size: usize,
    ) -> Result<usize, OutboxError> {
        let count = self
            .repository
            .purge_published(retention_secs, batch_size)
            .await?;
        if count > 0 {
            self.total_purged.fetch_add(count as u64, Ordering::SeqCst);
            tracing::info!(purged = count, "Outbox sweeper purged published messages");
        }
        Ok(count)
    }

    /// Spawns a background maintenance sweeper that periodically purges old published outbox rows.
    pub fn start_sweeper(&self, config: OutboxSweeperConfig) -> tokio::task::JoinHandle<()> {
        let relay = self.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            while !*shutdown_rx.borrow() {
                if let Err(err) = relay
                    .sweep_published(config.retention_secs, config.batch_size)
                    .await
                {
                    tracing::error!(error = %err, "Outbox background sweeper encountered an error");
                }
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|&stopped| stopped) => { break; }
                    _ = sleep(config.interval) => {},
                }
            }
        })
    }

    /// Creates a Rume [`HealthCheck`](rume_foundation::health::HealthCheck) for supervising this relay's operational health.
    pub fn health_check(&self, name: impl Into<String>) -> RelayHealthCheck<R> {
        RelayHealthCheck::new(name, self.clone())
    }

    /// Spawns the background polling loop using the configured interval and batch size.
    fn spawn_poll_loop(
        &self,
        guard: Option<rume_foundation::runtime::RuntimeTaskGuard>,
    ) -> tokio::task::JoinHandle<()> {
        let relay = self.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            let _guard = guard;
            let interval = relay.config.poll_interval;
            let batch = relay.config.batch_size;
            while !*shutdown_rx.borrow() {
                match relay.poll_and_dispatch(batch).await {
                    Ok(res) => {
                        relay.consecutive_errors.store(0, Ordering::SeqCst);
                        if res.failed_transitions > 0 {
                            relay
                                .failed_transitions
                                .fetch_add(res.failed_transitions as u64, Ordering::SeqCst);
                            tracing::error!(
                                published = res.published,
                                retried = res.retried,
                                failed_transitions = res.failed_transitions,
                                "Outbox relay encountered failed message state transitions"
                            );
                        }
                    }
                    Err(err) => {
                        relay.consecutive_errors.fetch_add(1, Ordering::SeqCst);
                        relay.total_errors.fetch_add(1, Ordering::SeqCst);
                        if let Ok(mut g) = relay.last_error.write() {
                            *g = Some(err.to_string());
                        }
                        tracing::error!(error = %err, "Outbox relay background dispatch error");
                    }
                }
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|&stopped| stopped) => { break; }
                    _ = sleep(interval) => {},
                }
            }
        })
    }

    /// Consumes the relay, starts its polling loop with the configured interval, and
    /// returns a supervising handle.
    ///
    /// The handle owns the two-phase shutdown (stop polling, drain, join) under one
    /// timeout budget. Starting is consuming, so a relay cannot be started twice;
    /// clone it before starting if another owner is genuinely needed.
    pub fn start(self) -> OutboxRelayHandle<R> {
        let task = self.spawn_poll_loop(None);
        OutboxRelayHandle::new(self, task)
    }

    /// Consumes the relay, starts its polling loop with `interval`, and returns a
    /// supervising handle.
    pub fn start_with_interval(self, interval: Duration) -> OutboxRelayHandle<R> {
        self.start_with_interval_guarded(interval, None)
    }

    /// Starts the polling loop with `interval`, reporting its fate through
    /// `guard` when one is supplied.
    pub(crate) fn start_with_interval_guarded(
        self,
        interval: Duration,
        guard: Option<rume_foundation::runtime::RuntimeTaskGuard>,
    ) -> OutboxRelayHandle<R> {
        let mut config = self.config.clone();
        config.poll_interval = interval;
        let mut relay = self;
        relay.config = config;
        let task = relay.spawn_poll_loop(guard);
        OutboxRelayHandle::new(relay, task)
    }

    /// Requests shutdown and drains remaining pending messages within `timeout`.
    ///
    /// # Graceful Shutdown & Absolute Deadline Invariants:
    /// This method guarantees that shutdown **never hangs** beyond `timeout`, even if the underlying
    /// database repository experiences transient stalls, high connection latency, or deadlocks.
    ///
    /// An absolute deadline (`start + timeout`) is established upfront. Every asynchronous operation
    /// inside the drain loop—including checking [`OutboxRepository::pending_count`], dispatching batches
    /// via [`OutboxRelay::poll_and_dispatch`], and inter-batch sleep—is strictly bounded by the
    /// remaining duration until `deadline`. If any operation exceeds the deadline, it aborts cleanly,
    /// logs a warning, and returns `Ok(false)` rather than blocking process termination.
    ///
    /// Returns `Ok(true)` if all messages were drained, `Ok(false)` if the drain
    /// timed out, or `Err(err)` if an unrecoverable repository error occurred while
    /// checking pending count or dispatching messages.
    pub async fn try_drain(&self, timeout: Duration) -> Result<bool, OutboxError> {
        self.is_stopping.store(true, Ordering::SeqCst);
        // Why: `send_replace(true)` retains the shutdown flag even when no background loop
        // has subscribed yet, whereas `send(true)` drops the value when `receiver_count() == 0`.
        self.shutdown_tx.send_replace(true);
        // Why: use `tokio::time::Instant` so `try_drain` respects paused virtual time in tests
        // and aligns with `tokio::time::timeout` / `tokio::time::sleep` (`RC-35`).
        let start = tokio::time::Instant::now();
        let deadline = start + timeout;
        let mut idle_backoff = Duration::from_millis(20);

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::warn!("Outbox relay drain timed out");
                return Ok(false);
            }
            let remaining = deadline.saturating_duration_since(now);

            let count = match tokio::time::timeout(remaining, self.repository.pending_count()).await
            {
                Ok(Ok(c)) => c,
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    tracing::warn!("Outbox relay drain timed out while checking pending count");
                    return Ok(false);
                }
            };

            if count == 0 {
                return Ok(true);
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::warn!(
                    remaining = count,
                    "Outbox relay drain timed out with messages remaining"
                );
                return Ok(false);
            }
            let remaining = deadline.saturating_duration_since(now);

            let res = match tokio::time::timeout(
                remaining,
                self.poll_and_dispatch(self.config.batch_size),
            )
            .await
            {
                Ok(Ok(res)) => res,
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    tracing::warn!(
                        remaining = count,
                        "Outbox relay drain timed out during message dispatch"
                    );
                    return Ok(false);
                }
            };

            if !res.is_success() {
                return Err(OutboxError::Repository(format!(
                    "outbox relay encountered {} failed state transitions during drain",
                    res.failed_transitions
                )));
            }

            if res.total_processed() > 0 {
                // Progress was made; reset backoff and immediately check/drain the next batch.
                idle_backoff = Duration::from_millis(20);
                continue;
            }

            // Why: `pending_count > 0` but `poll_and_dispatch` claimed 0 rows (only
            // future-retry or peer-inflight rows remain). Use bounded exponential backoff
            // instead of 20ms busy-spinning (`RC-35`).
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let remaining = deadline.saturating_duration_since(now);
            let sleep_dur = idle_backoff.min(remaining);
            if sleep_dur.is_zero() {
                return Ok(false);
            }
            sleep(sleep_dur).await;
            idle_backoff = (idle_backoff * 2).min(Duration::from_millis(500));
        }
    }

    /// Requests shutdown and drains remaining pending messages within `timeout`.
    ///
    /// Returns the typed [`DrainOutcome`] so a timeout is never confused with a
    /// fatal failure: [`DrainOutcome::Drained`] on success,
    /// [`DrainOutcome::TimedOut`] when the budget elapsed, or
    /// [`DrainOutcome::Failed`] carrying the repository/dispatch error (which is
    /// also logged). Use [`DrainOutcome::into_error`] to recover the error.
    pub async fn drain(&self, timeout: Duration) -> DrainOutcome {
        match self.try_drain_outcome(timeout).await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::error!(error = %err, "Outbox relay failed to drain due to repository error");
                DrainOutcome::Failed(err)
            }
        }
    }

    /// Requests shutdown and drains within `timeout`, returning the typed
    /// outcome or the fatal error itself.
    pub async fn try_drain_outcome(&self, timeout: Duration) -> Result<DrainOutcome, OutboxError> {
        self.try_drain(timeout).await.map(|drained| {
            if drained {
                DrainOutcome::Drained
            } else {
                DrainOutcome::TimedOut
            }
        })
    }
}

/// Outcome of [`OutboxRelay::drain`] / [`OutboxRelay::try_drain_outcome`].
#[derive(Debug, PartialEq, Eq)]
pub enum DrainOutcome {
    /// Every pending message was dispatched.
    Drained,
    /// The timeout elapsed before the outbox was empty; messages may remain.
    TimedOut,
    /// A fatal repository or dispatch error occurred.
    Failed(OutboxError),
}

impl DrainOutcome {
    /// Returns `true` only when the relay fully drained.
    pub fn is_drained(&self) -> bool {
        matches!(self, Self::Drained)
    }

    /// Returns the fatal error, if any, without discarding it.
    pub fn into_error(self) -> Option<OutboxError> {
        match self {
            Self::Failed(err) => Some(err),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbox::message::OutboxMessage;
    use crate::outbox::repository::{BoxFuture, OutboxRepository};
    use std::sync::Arc;
    use std::time::Duration;

    /// Repository whose pending count always fails, standing in for a fatal DB error.
    #[derive(Debug)]
    struct FailingRepo;

    impl OutboxRepository for FailingRepo {
        fn save(&self, _msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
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
            _lease_duration_secs: u64,
        ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
            Box::pin(async { Ok(Vec::new()) })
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
            Box::pin(async { Err(OutboxError::Repository("connection lost".into())) })
        }

        fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
            Box::pin(async { Ok(0) })
        }
    }

    #[tokio::test]
    async fn drain_preserves_fatal_repository_error() {
        let relay = OutboxRelay::new(Arc::new(FailingRepo), |_msg| async { Ok(()) });
        let outcome = relay.drain(Duration::from_millis(50)).await;
        assert!(!outcome.is_drained());
        match outcome.into_error() {
            Some(OutboxError::Repository(message)) => {
                assert!(message.contains("connection lost"));
            }
            other => panic!("fatal repository error must be preserved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drain_reports_drained_for_empty_outbox() {
        #[derive(Debug)]
        struct EmptyRepo;
        impl OutboxRepository for EmptyRepo {
            fn save(&self, _msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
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
                _lease_duration_secs: u64,
            ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
                Box::pin(async { Ok(Vec::new()) })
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

        let relay = OutboxRelay::new(Arc::new(EmptyRepo), |_msg| async { Ok(()) });
        let outcome = relay.drain(Duration::from_millis(50)).await;
        assert_eq!(outcome, DrainOutcome::Drained);
        assert!(outcome.is_drained());
        assert!(outcome.into_error().is_none());
    }
    #[tokio::test(start_paused = true)]
    async fn outbox_relay_aborts_non_cooperative_future_on_lease_loss() {
        use std::sync::atomic::AtomicUsize;

        #[derive(Debug)]
        struct LeaseRepo {
            renew_calls: AtomicUsize,
        }

        impl OutboxRepository for LeaseRepo {
            fn recover_expired_claims(
                &self,
                _max_lease_age_secs: u64,
            ) -> BoxFuture<'_, Result<usize, OutboxError>> {
                Box::pin(async { Ok(0) })
            }
            fn save(&self, _msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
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
                _lease_duration_secs: u64,
            ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
                Box::pin(async {
                    let mut msg = OutboxMessage::new("m1", "order.created", b"{}".to_vec());
                    msg.lease_token = Some("token-1".to_owned());
                    Ok(vec![msg])
                })
            }
            fn renew_outbox_lease(
                &self,
                _id: &str,
                _lease_token: &str,
                _extension_secs: u64,
            ) -> BoxFuture<'_, Result<(), OutboxError>> {
                let call = self.renew_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call == 0 {
                        Ok(())
                    } else {
                        Err(OutboxError::Repository("lease gone".into()))
                    }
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
            fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
                Box::pin(async { Ok(0) })
            }
            fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
                Box::pin(async { Ok(0) })
            }
        }

        struct DropNotify(Arc<tokio::sync::Notify>);
        impl Drop for DropNotify {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let dropped = Arc::new(tokio::sync::Notify::new());
        let dispatcher_dropped = Arc::clone(&dropped);
        let relay = OutboxRelay::new_cancellable(
            Arc::new(LeaseRepo {
                renew_calls: AtomicUsize::new(0),
            }),
            move |_msg, _cancel| {
                let dropped = Arc::clone(&dispatcher_dropped);
                async move {
                    let _guard = DropNotify(dropped);
                    std::future::pending::<Result<(), OutboxError>>().await
                }
            },
        )
        .with_config(OutboxRelayConfig {
            dispatch_timeout: None,
            ..OutboxRelayConfig::default()
        });

        let (poll, ()) = tokio::join!(relay.poll_and_dispatch(1), dropped.notified());
        poll.expect("lease loss is a dispatch failure, not a repository error");
    }
}
