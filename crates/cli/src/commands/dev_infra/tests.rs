use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use chrono::Utc;
use tempfile::TempDir;

use super::*;

fn plan_from(pairs: &[(&str, &str)]) -> InfraPlan {
    let values: BTreeMap<String, String> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    InfraPlan::from_lookup(|key| values.get(key).cloned())
}

fn dead_endpoint() -> Endpoint {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    Endpoint {
        host: addr.ip().to_string(),
        port: addr.port(),
    }
}

/// A Redis URL nothing is listening on, so provisioning cannot "reuse" a real
/// server that happens to run on the default port (CI runs one).
fn dead_redis_url() -> String {
    let endpoint = dead_endpoint();
    format!("redis://{}:{}", endpoint.host, endpoint.port)
}

#[derive(Clone)]
struct FakeRuntime {
    available: bool,
    fail_stop: bool,
    endpoint: Endpoint,
    log: Arc<Mutex<Vec<String>>>,
}

impl FakeRuntime {
    fn new(available: bool, endpoint: Endpoint) -> Self {
        Self {
            available,
            fail_stop: false,
            endpoint,
            log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn failing_stop(available: bool, endpoint: Endpoint) -> Self {
        Self {
            fail_stop: true,
            ..Self::new(available, endpoint)
        }
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().expect("log").clone()
    }
}

impl ContainerRuntime for FakeRuntime {
    fn available(&mut self) -> BoxFuture<'_, bool> {
        let available = self.available;
        self.log.lock().expect("log").push("available".to_string());
        Box::pin(async move { available })
    }

    fn start(
        &mut self,
        service: &InfraService,
        _namespace: &str,
    ) -> BoxFuture<'_, Result<StartedService, String>> {
        let kind = service.kind;
        let endpoint = self.endpoint.clone();
        self.log
            .lock()
            .expect("log")
            .push(format!("start:{}", kind.as_str()));
        Box::pin(async move {
            Ok(StartedService {
                url: url_for_endpoint(kind, &endpoint),
                endpoint: endpoint.clone(),
                container_id: "fake-container".to_string(),
            })
        })
    }

    fn adopt(&mut self, container_id: String) {
        self.log
            .lock()
            .expect("log")
            .push(format!("adopt:{container_id}"));
    }

    fn stop_all(&mut self) -> BoxFuture<'_, Result<(), String>> {
        self.log.lock().expect("log").push("stop_all".to_string());
        let fail = self.fail_stop;
        Box::pin(async move {
            if fail {
                Err("fake teardown failure".to_string())
            } else {
                Ok(())
            }
        })
    }

    fn keep_all(&mut self) -> BoxFuture<'_, ()> {
        self.log.lock().expect("log").push("keep_all".to_string());
        Box::pin(async {})
    }
}

fn make_infra(
    plan: InfraPlan,
    mode: InfraMode,
    runtime: FakeRuntime,
    keep: bool,
    dir: &TempDir,
) -> PlannedInfra<FakeRuntime> {
    PlannedInfra::new(
        plan,
        mode,
        "test-namespace",
        dir.path().join("state.json"),
        dir.path().join("fallback.sqlite"),
        runtime,
        keep,
    )
    .with_probe_timeout(Duration::from_millis(100))
}

#[test]
fn plan_derives_database_and_configured_brokers() {
    let empty = plan_from(&[]);
    assert_eq!(empty.services.len(), 1);
    let database = empty.database().expect("database");
    assert_eq!(database.kind, ServiceKind::Sqlite);
    assert!(database.required);
    assert_eq!(database.env_var, "DATABASE_URL");
    assert!(!database.configured);

    let plan = plan_from(&[
        ("DATABASE_URL", "postgres://app:secret@localhost:5432/app"),
        ("REDIS_URL", "redis://127.0.0.1:6380"),
        ("NATS_URL", "nats://127.0.0.1"),
        ("RABBITMQ_URL", "amqp://guest:guest@127.0.0.1:5673"),
    ]);
    let kinds: Vec<ServiceKind> = plan.services.iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        vec![
            ServiceKind::Postgres,
            ServiceKind::Redis,
            ServiceKind::Nats,
            ServiceKind::RabbitMq
        ]
    );
    assert_eq!(
        plan.service(ServiceKind::Redis)
            .and_then(|s| s.endpoint.as_ref())
            .map(|e| e.port),
        Some(6380)
    );
    assert_eq!(
        plan.service(ServiceKind::Nats)
            .and_then(|s| s.endpoint.as_ref())
            .map(|e| e.port),
        Some(4222)
    );

    let mysql = plan_from(&[("DATABASE_URL", "mysql://root@localhost/app")]);
    assert_eq!(
        mysql.database().map(|service| service.kind),
        Some(ServiceKind::Mysql)
    );
    let sqlite = plan_from(&[("DATABASE_URL", "sqlite://local.db")]);
    assert_eq!(
        sqlite.database().map(|service| service.kind),
        Some(ServiceKind::Sqlite)
    );
    assert!(sqlite.database().expect("database").configured);
}

#[test]
fn endpoint_parsing_handles_defaults_credentials_and_ipv6() {
    assert_eq!(
        Endpoint::parse_url("postgres://user:pass@db.internal/app"),
        Some(Endpoint {
            host: "db.internal".to_string(),
            port: 5432
        })
    );
    assert_eq!(
        Endpoint::parse_url("redis://[::1]:6380/0"),
        Some(Endpoint {
            host: "::1".to_string(),
            port: 6380
        })
    );
    assert_eq!(
        Endpoint::parse_host_port("[::1]:6379"),
        Some(Endpoint {
            host: "::1".to_string(),
            port: 6379
        })
    );
    assert_eq!(Endpoint::parse_url("sqlite://local.db"), None);
}

#[tokio::test]
async fn probe_is_bounded_and_detects_a_listener() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let live = Endpoint {
        host: addr.ip().to_string(),
        port: addr.port(),
    };
    assert!(probe_endpoint(&live, Duration::from_millis(200)).await);
    assert!(!probe_endpoint(&dead_endpoint(), Duration::from_millis(200)).await);
}

#[test]
fn namespace_is_stable_and_branch_sensitive() {
    let root = Path::new("/tmp/rume-namespace-test");
    let first = namespace_for(root, Some("main"));
    assert_eq!(first, namespace_for(root, Some("main")));
    assert_ne!(first, namespace_for(root, Some("feature/x")));
    assert_ne!(first, namespace_for(root, None));
    assert_ne!(
        namespace_for(root, Some("main")),
        namespace_for(Path::new("/tmp/rume-other"), Some("main"))
    );
}

#[test]
fn branch_detection_reads_git_head() {
    let dir = TempDir::new().expect("temp dir");
    fs::create_dir_all(dir.path().join(".git")).expect("git dir");
    fs::write(
        dir.path().join(".git/HEAD"),
        "ref: refs/heads/feat/world-class-dx\n",
    )
    .expect("head");
    assert_eq!(
        detect_branch(dir.path()),
        Some("feat/world-class-dx".to_string())
    );
}

#[cfg(unix)]
#[test]
fn state_file_is_owner_only_even_when_it_already_exists() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join(".rume/dev/ns.json");
    fs::create_dir_all(path.parent().expect("parent")).expect("state dir");
    fs::write(&path, "{}").expect("loose file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");

    let state = InfraState {
        version: 1,
        namespace: "ns".to_string(),
        mode: InfraMode::Auto,
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        services: Vec::new(),
    };
    write_state(&path, &state).expect("write state");

    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(InfraState::load(&path).expect("load"), state);
}

#[tokio::test]
async fn auto_reuses_a_reachable_endpoint_without_starting_containers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let redis_url = format!("redis://{}:{}", addr.ip(), addr.port());
    let plan = plan_from(&[("REDIS_URL", redis_url.as_str())]);
    let runtime = FakeRuntime::new(false, dead_endpoint());
    let dir = TempDir::new().expect("temp dir");
    let mut infra = make_infra(plan, InfraMode::Auto, runtime.clone(), false, &dir);

    let outcome = infra.provision().await.expect("provision");
    let redis = outcome
        .services
        .iter()
        .find(|service| service.kind == ServiceKind::Redis)
        .expect("redis service");
    assert_eq!(redis.source, ServiceSource::Reused);
    assert!(!outcome.env.contains_key("REDIS_URL"));
    assert!(
        runtime
            .log()
            .iter()
            .all(|entry| !entry.starts_with("start:"))
    );
}

#[tokio::test]
async fn docker_mode_fails_closed_without_docker() {
    let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:6379")]);
    let runtime = FakeRuntime::new(false, dead_endpoint());
    let dir = TempDir::new().expect("temp dir");
    let mut infra = make_infra(plan, InfraMode::Docker, runtime, false, &dir);

    let error = infra.provision().await.expect_err("docker is required");
    assert!(matches!(
        error,
        InfraError::DockerUnavailable {
            service: ServiceKind::Sqlite
        }
    ));
    assert!(!dir.path().join("state.json").exists());
}

#[tokio::test]
async fn docker_mode_with_only_sqlite_does_not_require_docker() {
    let runtime = FakeRuntime::new(false, dead_endpoint());
    let dir = TempDir::new().expect("temp dir");
    let mut infra = make_infra(
        plan_from(&[]),
        InfraMode::Docker,
        runtime.clone(),
        false,
        &dir,
    );

    let outcome = infra.provision().await.expect("sqlite needs no docker");
    assert_eq!(outcome.services[0].kind, ServiceKind::Sqlite);
    assert_eq!(outcome.services[0].source, ServiceSource::Fallback);
    assert!(runtime.log().is_empty());
}

#[tokio::test]
async fn fake_runtime_provision_then_shutdown_ordering() {
    let redis_url = dead_redis_url();
    let plan = plan_from(&[("REDIS_URL", redis_url.as_str())]);
    let endpoint = dead_endpoint();
    let runtime = FakeRuntime::new(true, endpoint);
    let dir = TempDir::new().expect("temp dir");
    let mut infra = make_infra(
        plan.clone(),
        InfraMode::Docker,
        runtime.clone(),
        false,
        &dir,
    );

    infra.provision().await.expect("provision");
    infra.shutdown().await.expect("shutdown");
    assert_eq!(
        runtime.log(),
        vec![
            "available".to_string(),
            "start:redis".to_string(),
            "stop_all".to_string()
        ]
    );
    assert!(!dir.path().join("state.json").exists());

    let kept_runtime = FakeRuntime::new(true, dead_endpoint());
    let mut kept = make_infra(plan, InfraMode::Docker, kept_runtime.clone(), true, &dir);
    kept.provision().await.expect("provision");
    kept.shutdown().await.expect("shutdown");
    assert_eq!(
        kept_runtime.log(),
        vec![
            "available".to_string(),
            "start:redis".to_string(),
            "keep_all".to_string()
        ]
    );
    assert!(dir.path().join("state.json").exists());
}

#[tokio::test]
async fn infra_none_never_probes_or_starts() {
    let plan = plan_from(&[
        ("DATABASE_URL", "postgres://localhost/app"),
        ("REDIS_URL", "redis://127.0.0.1:6379"),
    ]);
    let runtime = FakeRuntime::new(true, dead_endpoint());
    let dir = TempDir::new().expect("temp dir");
    let mut infra = make_infra(plan, InfraMode::None, runtime.clone(), false, &dir);

    let outcome = infra.provision().await.expect("provision");
    assert!(outcome.env.is_empty());
    assert!(
        outcome
            .services
            .iter()
            .all(|service| service.source == ServiceSource::Skipped)
    );
    assert!(runtime.log().is_empty());
}

#[tokio::test]
async fn kept_container_endpoint_is_reused_and_adopted() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let endpoint = Endpoint {
        host: addr.ip().to_string(),
        port: addr.port(),
    };
    let dir = TempDir::new().expect("temp dir");
    let state = InfraState {
        version: 1,
        namespace: "test-namespace".to_string(),
        mode: InfraMode::Auto,
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        services: vec![ProvisionedService {
            kind: ServiceKind::Redis,
            env_var: "REDIS_URL".to_string(),
            source: ServiceSource::Started,
            endpoint: Some(endpoint.to_string()),
            container_id: Some("kept-container".to_string()),
        }],
    };
    write_state(&dir.path().join("state.json"), &state).expect("state");

    let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:1")]);
    let runtime = FakeRuntime::new(false, dead_endpoint());
    let mut infra = make_infra(plan, InfraMode::Auto, runtime.clone(), false, &dir);

    let outcome = infra.provision().await.expect("provision");
    let redis = outcome
        .services
        .iter()
        .find(|service| service.kind == ServiceKind::Redis)
        .expect("redis");
    assert_eq!(redis.source, ServiceSource::Reused);
    assert_eq!(
        outcome.env.get("REDIS_URL"),
        Some(&format!("redis://{endpoint}"))
    );
    assert!(runtime.log().contains(&"adopt:kept-container".to_string()));
}

#[tokio::test]
async fn auto_without_docker_falls_back_loudly() {
    let plan = plan_from(&[("DATABASE_URL", "postgres://127.0.0.1:1/app")]);
    let runtime = FakeRuntime::new(false, dead_endpoint());
    let dir = TempDir::new().expect("temp dir");
    let mut infra = make_infra(plan, InfraMode::Auto, runtime, false, &dir);

    let outcome = infra.provision().await.expect("provision");
    let database = outcome
        .services
        .iter()
        .find(|service| service.kind == ServiceKind::Postgres)
        .expect("database");
    assert_eq!(database.source, ServiceSource::Fallback);
    assert!(
        outcome
            .env
            .get("DATABASE_URL")
            .is_some_and(|url| url.starts_with("sqlite://"))
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("falling back to SQLite"))
    );
}

fn state_with(namespace: &str, updated_at: &str, container_id: Option<&str>) -> InfraState {
    InfraState {
        version: 1,
        namespace: namespace.to_string(),
        mode: InfraMode::Auto,
        updated_at: updated_at.to_string(),
        services: container_id
            .map(|container_id| {
                vec![ProvisionedService {
                    kind: ServiceKind::Redis,
                    env_var: "REDIS_URL".to_string(),
                    source: ServiceSource::Started,
                    endpoint: Some("127.0.0.1:6379".to_string()),
                    container_id: Some(container_id.to_string()),
                }]
            })
            .unwrap_or_default(),
    }
}

#[test]
fn duration_parsing_accepts_suffixes_and_plain_seconds() {
    assert_eq!(parse_duration("7d"), Ok(DEFAULT_STALE_AFTER));
    assert_eq!(parse_duration("24h"), Ok(Duration::from_secs(86_400)));
    assert_eq!(parse_duration("90m"), Ok(Duration::from_secs(5_400)));
    assert_eq!(parse_duration("45"), Ok(Duration::from_secs(45)));
    assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
    assert_eq!(parse_duration(" 2D "), Ok(Duration::from_secs(2 * 86_400)));
    assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
}

#[test]
fn duration_parsing_rejects_invalid_input() {
    for value in ["", "d", "-5", "1.5h", "7w", "abc", "99999999999999999999d"] {
        assert!(
            parse_duration(value).is_err(),
            "expected '{value}' to be rejected"
        );
    }
}

#[test]
fn gc_policy_respects_infra_none_and_keep() {
    assert!(should_gc(InfraMode::Auto, false));
    assert!(should_gc(InfraMode::Docker, false));
    assert!(!should_gc(InfraMode::None, false));
    assert!(!should_gc(InfraMode::Auto, true));
    assert!(!should_gc(InfraMode::None, true));
}

#[tokio::test]
async fn gc_removes_only_stale_namespaces_and_keeps_active_and_fresh() {
    use chrono::TimeZone;

    let dir = TempDir::new().expect("temp dir");
    let state_dir = dir.path().join(STATE_DIR);
    fs::create_dir_all(&state_dir).expect("state dir");
    let now = Utc
        .with_ymd_and_hms(2026, 12, 4, 12, 0, 0)
        .single()
        .expect("valid instant");

    let day = 86_400;
    write_state(
        &state_dir.join("active.json"),
        &state_with(
            "active",
            &(now - chrono::Duration::days(30)).to_rfc3339(),
            None,
        ),
    )
    .expect("active state");
    write_state(
        &state_dir.join("fresh.json"),
        &state_with(
            "fresh",
            &(now - chrono::Duration::days(1)).to_rfc3339(),
            None,
        ),
    )
    .expect("fresh state");
    write_state(
        &state_dir.join("stale.json"),
        &state_with(
            "stale",
            &(now - chrono::Duration::days(8)).to_rfc3339(),
            Some("stale-container"),
        ),
    )
    .expect("stale state");
    fs::write(state_dir.join("stale.sqlite"), b"local db").expect("stale sqlite");
    fs::write(state_dir.join("corrupt.json"), b"{ not json").expect("corrupt state");

    let runtime = FakeRuntime::new(false, dead_endpoint());
    let report = gc_stale_namespaces(
        &state_dir,
        "active",
        Duration::from_secs(7 * day),
        runtime.clone(),
        now,
    )
    .await;

    assert_eq!(report.removed, vec!["stale".to_string()]);
    assert!(report.kept.contains(&KeptNamespace {
        namespace: "active".to_string(),
        reason: GcReason::Active,
    }));
    assert!(report.kept.contains(&KeptNamespace {
        namespace: "fresh".to_string(),
        reason: GcReason::Fresh,
    }));
    assert!(report.kept.contains(&KeptNamespace {
        namespace: "corrupt".to_string(),
        reason: GcReason::Corrupt,
    }));
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("corrupt dev state")),
        "corrupt state must be reported: {:?}",
        report.warnings
    );

    assert!(state_dir.join("active.json").exists());
    assert!(state_dir.join("fresh.json").exists());
    assert!(!state_dir.join("stale.json").exists());
    assert!(!state_dir.join("stale.sqlite").exists());
    assert!(state_dir.join("corrupt.json").exists());
    assert_eq!(
        runtime.log(),
        vec!["adopt:stale-container".to_string(), "stop_all".to_string()]
    );
}

#[tokio::test]
async fn gc_falls_back_to_file_mtime_when_timestamp_is_invalid() {
    use chrono::TimeZone;

    let dir = TempDir::new().expect("temp dir");
    let state_dir = dir.path().join(STATE_DIR);
    fs::create_dir_all(&state_dir).expect("state dir");
    let path = state_dir.join("old.json");
    write_state(&path, &state_with("old", "not-a-timestamp", None)).expect("state");

    let now = Utc
        .with_ymd_and_hms(2026, 12, 4, 12, 0, 0)
        .single()
        .expect("valid instant");
    let mtime = SystemTime::UNIX_EPOCH
        + Duration::from_secs(u64::try_from(now.timestamp()).expect("positive") - 10 * 86_400);
    fs::File::options()
        .write(true)
        .open(&path)
        .expect("open state")
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .expect("set mtime");

    let report = gc_stale_namespaces(
        &state_dir,
        "active",
        Duration::from_secs(7 * 86_400),
        FakeRuntime::new(false, dead_endpoint()),
        now,
    )
    .await;

    assert_eq!(report.removed, vec!["old".to_string()]);
    assert!(!path.exists());
}

#[tokio::test]
async fn gc_keeps_state_when_teardown_fails() {
    let dir = TempDir::new().expect("temp dir");
    let state_dir = dir.path().join(STATE_DIR);
    fs::create_dir_all(&state_dir).expect("state dir");
    let path = state_dir.join("stale.json");
    write_state(
        &path,
        &state_with(
            "stale",
            &(Utc::now() - chrono::Duration::days(30)).to_rfc3339(),
            Some("stuck-container"),
        ),
    )
    .expect("state");

    let runtime = FakeRuntime::failing_stop(false, dead_endpoint());
    let report = gc_stale_namespaces(
        &state_dir,
        "active",
        DEFAULT_STALE_AFTER,
        runtime,
        Utc::now(),
    )
    .await;

    assert!(report.removed.is_empty());
    assert!(report.kept.contains(&KeptNamespace {
        namespace: "stale".to_string(),
        reason: GcReason::TeardownFailed,
    }));
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to stop containers"))
    );
    assert!(path.exists(), "state must survive a failed teardown");
}

#[tokio::test]
async fn fresh_tears_down_previous_namespace_then_provisions() {
    let dir = TempDir::new().expect("temp dir");
    let state_path = dir.path().join("state.json");
    write_state(
        &state_path,
        &state_with(
            "test-namespace",
            "2026-01-01T00:00:00Z",
            Some("old-container"),
        ),
    )
    .expect("old state");
    let sqlite = dir.path().join("fallback.sqlite");
    fs::write(&sqlite, b"old db").expect("old sqlite");

    let redis_url = dead_redis_url();
    let plan = plan_from(&[("REDIS_URL", redis_url.as_str())]);
    let runtime = FakeRuntime::new(true, dead_endpoint());
    let mut infra =
        make_infra(plan, InfraMode::Docker, runtime.clone(), false, &dir).with_fresh(true);

    let outcome = infra.provision().await.expect("fresh provision");
    assert!(
        outcome
            .services
            .iter()
            .any(|service| service.kind == ServiceKind::Redis
                && service.source == ServiceSource::Started)
    );
    assert_eq!(
        runtime.log(),
        vec![
            "adopt:old-container".to_string(),
            "stop_all".to_string(),
            "available".to_string(),
            "start:redis".to_string(),
        ]
    );
    assert!(!sqlite.exists(), "fresh must drop the local database");
    let state = InfraState::load(&state_path).expect("new state");
    assert_eq!(state.namespace, "test-namespace");
}

#[tokio::test]
async fn fresh_fails_closed_when_teardown_fails() {
    let dir = TempDir::new().expect("temp dir");
    let state_path = dir.path().join("state.json");
    write_state(
        &state_path,
        &state_with(
            "test-namespace",
            "2026-01-01T00:00:00Z",
            Some("stuck-container"),
        ),
    )
    .expect("old state");
    let sqlite = dir.path().join("fallback.sqlite");
    fs::write(&sqlite, b"old db").expect("old sqlite");

    let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:6379")]);
    let runtime = FakeRuntime::failing_stop(true, dead_endpoint());
    let mut infra =
        make_infra(plan, InfraMode::Docker, runtime.clone(), false, &dir).with_fresh(true);

    let error = infra.provision().await.expect_err("teardown must fail");
    assert!(matches!(error, InfraError::TeardownFailed { .. }));
    assert_eq!(
        runtime.log(),
        vec!["adopt:stuck-container".to_string(), "stop_all".to_string()]
    );
    assert!(state_path.exists(), "state must survive a failed teardown");
    assert!(sqlite.exists(), "database must survive a failed teardown");
}

#[tokio::test]
async fn shutdown_surfaces_teardown_failure_and_keeps_state() {
    let dir = TempDir::new().expect("temp dir");
    let state_path = dir.path().join("state.json");
    write_state(
        &state_path,
        &state_with(
            "test-namespace",
            "2026-01-01T00:00:00Z",
            Some("stuck-container"),
        ),
    )
    .expect("state");

    let runtime = FakeRuntime::failing_stop(false, dead_endpoint());
    let mut infra = make_infra(plan_from(&[]), InfraMode::Auto, runtime, false, &dir);
    let error = infra.shutdown().await.expect_err("teardown must fail");
    assert!(matches!(error, InfraError::TeardownFailed { .. }));
    assert!(state_path.exists());

    let kept_runtime = FakeRuntime::failing_stop(false, dead_endpoint());
    let mut kept = make_infra(
        plan_from(&[]),
        InfraMode::Auto,
        kept_runtime.clone(),
        true,
        &dir,
    );
    kept.shutdown().await.expect("--keep never tears down");
    assert_eq!(kept_runtime.log(), vec!["keep_all".to_string()]);
    assert!(state_path.exists());
}
