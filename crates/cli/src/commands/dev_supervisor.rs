//! Supervised child processes for `rume dev`.
//!
//! The dev server is more than one process in a real application: an HTTP
//! server, a job worker, a scheduler, and an outbox relay. They must start in a
//! defined order, log with a role label, restart with backoff, stop retrying
//! when they crash-loop, and drain in a defined order on Ctrl-C.
//!
//! This module owns that policy. It is generic over [`RoleSpawner`] so the
//! process lifecycle can be tested deterministically with fake children.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::commands::dev_logs::LogBuffer;

/// A process role in the development stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DevRole {
    /// HTTP server.
    Server,
    /// Background job worker.
    Worker,
    /// Cron scheduler.
    Scheduler,
    /// Transactional outbox relay.
    Relay,
}

impl DevRole {
    /// All roles.
    pub const ALL: &'static [Self] = &[Self::Server, Self::Worker, Self::Scheduler, Self::Relay];

    /// Start order: the server comes up first so the developer can hit it.
    pub const START_ORDER: &'static [Self] =
        &[Self::Server, Self::Relay, Self::Scheduler, Self::Worker];

    /// Drain order: stop accepting traffic, finish jobs, stop scheduling, stop relaying.
    pub const DRAIN_ORDER: &'static [Self] =
        &[Self::Server, Self::Worker, Self::Scheduler, Self::Relay];

    /// Stable lowercase name used in logs, env, and CLI flags.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Worker => "worker",
            Self::Scheduler => "scheduler",
            Self::Relay => "relay",
        }
    }

    /// Parses a role name.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "server" => Some(Self::Server),
            "worker" => Some(Self::Worker),
            "scheduler" => Some(Self::Scheduler),
            "relay" => Some(Self::Relay),
            _ => None,
        }
    }
}

/// Exit information normalized away from `std::process::ExitStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitOutcome {
    /// Whether the process exited successfully.
    pub success: bool,
    /// Exit code, when the platform reports one.
    pub code: Option<i32>,
}

impl From<std::process::ExitStatus> for ExitOutcome {
    fn from(status: std::process::ExitStatus) -> Self {
        Self {
            success: status.success(),
            code: status.code(),
        }
    }
}

/// A spawned child process.
pub trait DevChild: Send + 'static {
    /// Returns the exit outcome if the child has exited.
    fn try_wait(&mut self) -> Result<Option<ExitOutcome>, String>;

    /// Stops the child and waits for it, bounded by the caller's timeout.
    fn terminate(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Creates role children.
pub trait RoleSpawner: Send + Sync + 'static {
    /// Child type.
    type Child: DevChild;

    /// Spawns `role`.
    fn spawn(&self, role: DevRole) -> Result<Self::Child, String>;
}

/// What to do after a child exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    /// Restart after the given backoff.
    RestartAfter(Duration),
    /// Too many exits in the window; stop restarting.
    CrashLoop,
}

/// Exponential backoff plus crash-loop detection.
#[derive(Debug, Clone)]
pub struct RestartPolicy {
    initial_backoff: Duration,
    max_backoff: Duration,
    crash_loop_threshold: usize,
    crash_loop_window: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(10),
            crash_loop_threshold: 5,
            crash_loop_window: Duration::from_secs(30),
        }
    }
}

impl RestartPolicy {
    /// Creates the default policy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the first backoff.
    #[cfg(test)]
    pub fn with_initial_backoff(mut self, backoff: Duration) -> Self {
        self.initial_backoff = backoff;
        self
    }

    /// Sets the backoff cap.
    #[cfg(test)]
    pub fn with_max_backoff(mut self, backoff: Duration) -> Self {
        self.max_backoff = backoff;
        self
    }

    /// Sets the crash-loop threshold and window.
    #[cfg(test)]
    pub fn with_crash_loop(mut self, threshold: usize, window: Duration) -> Self {
        self.crash_loop_threshold = threshold.max(1);
        self.crash_loop_window = window;
        self
    }

    /// Backoff for a 1-based attempt, capped at the maximum.
    pub fn backoff(&self, attempt: u32) -> Duration {
        let factor = 1_u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
        let millis = self
            .initial_backoff
            .as_millis()
            .saturating_mul(u128::from(factor))
            .min(self.max_backoff.as_millis());
        Duration::from_millis(millis as u64)
    }

    /// Records an exit and decides whether to restart.
    ///
    /// Exits older than the crash-loop window are forgotten first.
    pub fn decide(
        &self,
        attempt: u32,
        recent_exits: &mut VecDeque<Instant>,
        now: Instant,
    ) -> RestartDecision {
        recent_exits.push_back(now);
        while recent_exits
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > self.crash_loop_window)
        {
            recent_exits.pop_front();
        }

        if recent_exits.len() >= self.crash_loop_threshold {
            RestartDecision::CrashLoop
        } else {
            RestartDecision::RestartAfter(self.backoff(attempt))
        }
    }
}

/// Supervisor settings.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Roles to run. Defaults to the server alone.
    pub roles: Vec<DevRole>,
    /// Poll interval for child exits and pending restarts.
    pub tick: Duration,
    /// Restart policy.
    pub policy: RestartPolicy,
    /// Total budget for draining all roles during shutdown.
    pub drain_timeout: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            roles: vec![DevRole::Server],
            tick: Duration::from_millis(100),
            policy: RestartPolicy::new(),
            drain_timeout: Duration::from_secs(5),
        }
    }
}

/// Commands the watcher sends to a running supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorCommand {
    /// Drain every role and stop.
    Shutdown,
}

/// One drained role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainedRole {
    /// Role.
    pub role: DevRole,
    /// Whether it terminated within the shared budget.
    pub drained: bool,
}

/// Outcome of a supervisor run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupervisorReport {
    /// Successful spawns per role.
    pub spawns: BTreeMap<DevRole, u32>,
    /// Restarts after exits per role.
    pub restarts: BTreeMap<DevRole, u32>,
    /// The role that crashed repeatedly, if any.
    pub crash_loop: Option<DevRole>,
    /// Drain results in drain order.
    pub drained: Vec<DrainedRole>,
    /// Spawn or wait errors.
    pub errors: Vec<String>,
}

enum ChildSlot<C> {
    Running(C),
    Waiting { until: Instant },
    Stopped,
}

/// Supervises role children.
pub struct Supervisor<S: RoleSpawner> {
    spawner: S,
    config: SupervisorConfig,
    slots: BTreeMap<DevRole, ChildSlot<S::Child>>,
    attempts: BTreeMap<DevRole, u32>,
    recent_exits: BTreeMap<DevRole, VecDeque<Instant>>,
    report: SupervisorReport,
}

impl<S: RoleSpawner> Supervisor<S> {
    /// Creates a supervisor.
    pub fn new(spawner: S, config: SupervisorConfig) -> Self {
        let mut slots = BTreeMap::new();
        for role in DevRole::ALL {
            slots.insert(*role, ChildSlot::Stopped);
        }
        Self {
            spawner,
            config,
            slots,
            attempts: BTreeMap::new(),
            recent_exits: BTreeMap::new(),
            report: SupervisorReport::default(),
        }
    }

    /// Runs until `Shutdown`, a crash loop, or the command channel closes.
    pub async fn run(
        mut self,
        commands: &mut mpsc::Receiver<SupervisorCommand>,
    ) -> SupervisorReport {
        self.start_all().await;

        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(SupervisorCommand::Shutdown) | None => break,
                },
                _ = tokio::time::sleep(self.config.tick) => {
                    self.poll().await;
                    if self.report.crash_loop.is_some() {
                        break;
                    }
                }
            }
        }

        self.drain_all().await;
        self.report
    }

    async fn start_all(&mut self) {
        for role in DevRole::START_ORDER {
            if self.config.roles.contains(role) {
                self.spawn(*role).await;
            }
        }
    }

    async fn spawn(&mut self, role: DevRole) {
        match self.spawner.spawn(role) {
            Ok(child) => {
                *self.report.spawns.entry(role).or_insert(0) += 1;
                self.slots.insert(role, ChildSlot::Running(child));
            }
            Err(err) => {
                self.report.errors.push(format!("{}: {err}", role.as_str()));
                self.handle_exit(role).await;
            }
        }
    }

    async fn poll(&mut self) {
        let mut exited = Vec::new();

        for role in DevRole::ALL {
            if let Some(ChildSlot::Running(child)) = self.slots.get_mut(role) {
                match child.try_wait() {
                    Ok(Some(outcome)) => {
                        println!(
                            "{}",
                            console::style(format!(
                                "[{}] exited ({}, {}); restarting with backoff...",
                                role.as_str(),
                                if outcome.success { "ok" } else { "failure" },
                                outcome
                                    .code
                                    .map(|code| format!("code {code}"))
                                    .unwrap_or_else(|| "signal".to_string())
                            ))
                            .yellow()
                        );
                        exited.push(*role);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.report
                            .errors
                            .push(format!("{}: wait failed: {err}", role.as_str()));
                        exited.push(*role);
                    }
                }
            }
        }

        for role in exited {
            self.slots.insert(role, ChildSlot::Stopped);
            self.handle_exit(role).await;
        }

        let now = Instant::now();
        let mut due = Vec::new();
        for role in DevRole::ALL {
            if let Some(ChildSlot::Waiting { until, .. }) = self.slots.get(role)
                && now >= *until
            {
                due.push(*role);
            }
        }
        for role in due {
            let attempt = self.attempts.get(&role).copied().unwrap_or(0);
            if attempt > 0 {
                *self.report.restarts.entry(role).or_insert(0) += 1;
            }
            self.spawn(role).await;
        }
    }

    async fn handle_exit(&mut self, role: DevRole) {
        let attempt = self.attempts.get(&role).copied().unwrap_or(0) + 1;
        self.attempts.insert(role, attempt);

        let now = Instant::now();
        let recent = self.recent_exits.entry(role).or_default();
        match self.config.policy.decide(attempt, recent, now) {
            RestartDecision::RestartAfter(backoff) => {
                println!(
                    "{}",
                    console::style(format!(
                        "[{}] restart in {}ms",
                        role.as_str(),
                        backoff.as_millis()
                    ))
                    .dim()
                );
                self.slots.insert(
                    role,
                    ChildSlot::Waiting {
                        until: now + backoff,
                    },
                );
            }
            RestartDecision::CrashLoop => {
                println!(
                    "{}",
                    console::style(format!(
                        "[{}] crash loop detected; stopping dev server",
                        role.as_str()
                    ))
                    .red()
                    .bold()
                );
                self.report.crash_loop = Some(role);
                self.slots.insert(role, ChildSlot::Stopped);
            }
        }
    }

    async fn drain_all(&mut self) {
        let deadline = Instant::now() + self.config.drain_timeout;

        for role in DevRole::DRAIN_ORDER {
            let Some(slot) = self.slots.get_mut(role) else {
                continue;
            };

            match slot {
                ChildSlot::Running(child) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let drained = if remaining.is_zero() {
                        false
                    } else {
                        tokio::time::timeout(remaining, child.terminate())
                            .await
                            .is_ok()
                    };
                    self.report.drained.push(DrainedRole {
                        role: *role,
                        drained,
                    });
                    *slot = ChildSlot::Stopped;
                }
                _ => *slot = ChildSlot::Stopped,
            }
        }
    }
}

/// Spawns the compiled application binary for each role.
#[derive(Debug, Clone)]
pub struct ProcessSpawner {
    program: std::ffi::OsString,
    base_args: Vec<String>,
    log_buffer: Option<LogBuffer>,
    dev_token: Option<String>,
    env: BTreeMap<String, String>,
}

impl ProcessSpawner {
    /// Creates a spawner for `program` with `base_args`.
    pub fn new(program: impl Into<std::ffi::OsString>, base_args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            base_args,
            log_buffer: None,
            dev_token: None,
            env: BTreeMap::new(),
        }
    }

    /// Injects environment variables (for example provisioned infrastructure URLs).
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    /// Captures child output into `buffer` in addition to printing it.
    pub fn with_log_buffer(mut self, buffer: LogBuffer) -> Self {
        self.log_buffer = Some(buffer);
        self
    }

    /// Passes the dashboard token to children as `RUME_DEV_TOKEN`.
    pub fn with_dev_token(mut self, token: impl Into<String>) -> Self {
        self.dev_token = Some(token.into());
        self
    }
}

impl RoleSpawner for ProcessSpawner {
    type Child = ProcessChild;

    fn spawn(&self, role: DevRole) -> Result<ProcessChild, String> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.base_args)
            .arg(format!("--rume-role={}", role.as_str()))
            .env("RUME_ROLE", role.as_str())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(token) = &self.dev_token {
            command.env("RUME_DEV_TOKEN", token);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }

        let mut child = command
            .spawn()
            .map_err(|err| format!("failed to spawn {}: {err}", role.as_str()))?;

        if let Some(stdout) = child.stdout.take() {
            pipe_logs(role, stdout, self.log_buffer.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            pipe_logs(role, stderr, self.log_buffer.clone());
        }

        Ok(ProcessChild { child })
    }
}

fn pipe_logs<R>(role: DevRole, reader: R, buffer: Option<LogBuffer>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let label = match role {
                DevRole::Server => console::style("[server]").green(),
                DevRole::Worker => console::style("[worker]").blue(),
                DevRole::Scheduler => console::style("[scheduler]").magenta(),
                DevRole::Relay => console::style("[relay]").yellow(),
            };
            println!("{label} {line}");
            if let Some(buffer) = &buffer {
                buffer.push(role.as_str(), &line);
            }
        }
    });
}

/// A real child process.
#[derive(Debug)]
pub struct ProcessChild {
    child: tokio::process::Child,
}

impl DevChild for ProcessChild {
    fn try_wait(&mut self) -> Result<Option<ExitOutcome>, String> {
        self.child
            .try_wait()
            .map(|status| status.map(ExitOutcome::from))
            .map_err(|err| err.to_string())
    }

    fn terminate(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some(pid) = self.child.id() {
                // Why SIGTERM first: the supervised roles (server, worker,
                // relay) drain in-flight work on SIGTERM, while `Child::kill`
                // would SIGKILL them mid-request. `kill` runs as a subprocess
                // so the crate stays `#![forbid(unsafe_code)]`.
                let _ = std::process::Command::new("kill")
                    .arg("-TERM")
                    .arg(pid.to_string())
                    .status();
                if tokio::time::timeout(TERMINATION_GRACE, self.child.wait())
                    .await
                    .is_ok()
                {
                    return;
                }
            }
            // Unresponsive (or non-Unix): escalate to SIGKILL.
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        })
    }
}

/// How long a child gets to exit after SIGTERM before it is killed.
#[cfg(unix)]
const TERMINATION_GRACE: Duration = Duration::from_secs(3);

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone)]
    struct FakeSpawner {
        log: Arc<Mutex<Vec<String>>>,
        exits_left: Arc<Mutex<BTreeMap<DevRole, u32>>>,
    }

    impl FakeSpawner {
        fn new() -> Self {
            Self {
                log: Arc::new(Mutex::new(Vec::new())),
                exits_left: Arc::new(Mutex::new(BTreeMap::new())),
            }
        }

        fn with_exits(self, role: DevRole, count: u32) -> Self {
            self.exits_left.lock().unwrap().insert(role, count);
            self
        }
    }

    struct FakeChild {
        role: DevRole,
        exit_on_poll: bool,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl RoleSpawner for FakeSpawner {
        type Child = FakeChild;

        fn spawn(&self, role: DevRole) -> Result<FakeChild, String> {
            self.log
                .lock()
                .unwrap()
                .push(format!("spawn:{}", role.as_str()));
            let mut exits = self.exits_left.lock().unwrap();
            let remaining = exits.get_mut(&role).copied().unwrap_or(0);
            if remaining > 0 {
                *exits.get_mut(&role).unwrap() -= 1;
            }
            Ok(FakeChild {
                role,
                exit_on_poll: remaining > 0,
                log: Arc::clone(&self.log),
            })
        }
    }

    impl DevChild for FakeChild {
        fn try_wait(&mut self) -> Result<Option<ExitOutcome>, String> {
            if self.exit_on_poll {
                self.exit_on_poll = false;
                Ok(Some(ExitOutcome {
                    success: false,
                    code: Some(1),
                }))
            } else {
                Ok(None)
            }
        }

        fn terminate(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            let role = self.role;
            let log = Arc::clone(&self.log);
            Box::pin(async move {
                log.lock()
                    .unwrap()
                    .push(format!("terminate:{}", role.as_str()));
            })
        }
    }

    fn config(roles: Vec<DevRole>) -> SupervisorConfig {
        SupervisorConfig {
            roles,
            tick: Duration::from_millis(10),
            ..SupervisorConfig::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn starts_in_start_order_and_drains_in_drain_order() {
        let spawner = FakeSpawner::new();
        let log = Arc::clone(&spawner.log);
        let mut commands = mpsc::channel(4);
        commands
            .0
            .send(SupervisorCommand::Shutdown)
            .await
            .expect("send");

        let report = Supervisor::new(
            spawner,
            config(vec![DevRole::Server, DevRole::Worker, DevRole::Relay]),
        )
        .run(&mut commands.1)
        .await;

        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "spawn:server",
                "spawn:relay",
                "spawn:worker",
                "terminate:server",
                "terminate:worker",
                "terminate:relay",
            ]
        );
        assert_eq!(
            report.drained.iter().map(|d| d.role).collect::<Vec<_>>(),
            [DevRole::Server, DevRole::Worker, DevRole::Relay]
        );
        assert!(report.drained.iter().all(|d| d.drained));
    }

    #[tokio::test(start_paused = true)]
    async fn restarts_after_backoff_and_reports_counts() {
        let spawner = FakeSpawner::new().with_exits(DevRole::Server, 1);
        let log = Arc::clone(&spawner.log);
        let mut commands = mpsc::channel(4);
        let tx = commands.0.clone();

        let handle = tokio::spawn(async move {
            Supervisor::new(spawner, config(vec![DevRole::Server]))
                .run(&mut commands.1)
                .await
        });

        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::sleep(Duration::from_secs(1)).await; // paused time advances through backoff
        tx.send(SupervisorCommand::Shutdown).await.expect("send");
        let report = handle.await.expect("join");

        let log = log.lock().unwrap().clone();
        assert_eq!(log.iter().filter(|line| *line == "spawn:server").count(), 2);
        assert_eq!(report.restarts.get(&DevRole::Server), Some(&1));
    }

    #[tokio::test(start_paused = true)]
    async fn crash_loop_stops_the_supervisor() {
        let spawner = FakeSpawner::new().with_exits(DevRole::Server, 10);
        let config = SupervisorConfig {
            policy: RestartPolicy::new().with_crash_loop(2, Duration::from_secs(60)),
            ..config(vec![DevRole::Server])
        };
        let mut commands = mpsc::channel(1);
        let _tx = commands.0;

        let report = tokio::time::timeout(
            Duration::from_secs(30),
            Supervisor::new(spawner, config).run(&mut commands.1),
        )
        .await
        .expect("crash loop terminates");

        assert_eq!(report.crash_loop, Some(DevRole::Server));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let policy = RestartPolicy::new()
            .with_initial_backoff(Duration::from_millis(100))
            .with_max_backoff(Duration::from_millis(500));

        assert_eq!(policy.backoff(0), Duration::from_millis(100));
        assert_eq!(policy.backoff(1), Duration::from_millis(200));
        assert_eq!(policy.backoff(2), Duration::from_millis(400));
        assert_eq!(policy.backoff(3), Duration::from_millis(500));
        assert_eq!(policy.backoff(30), Duration::from_millis(500));
    }

    #[test]
    fn crash_loop_window_expires_old_exits() {
        let policy = RestartPolicy::new().with_crash_loop(2, Duration::from_secs(10));
        let now = Instant::now();
        let mut exits = VecDeque::new();

        assert!(matches!(
            policy.decide(1, &mut exits, now),
            RestartDecision::RestartAfter(_)
        ));
        assert_eq!(
            policy.decide(2, &mut exits, now + Duration::from_secs(1)),
            RestartDecision::CrashLoop
        );

        let mut exits = VecDeque::new();
        policy.decide(1, &mut exits, now);
        assert!(matches!(
            policy.decide(2, &mut exits, now + Duration::from_secs(11)),
            RestartDecision::RestartAfter(_)
        ));
    }

    #[test]
    fn role_parsing_is_stable() {
        for role in DevRole::ALL {
            assert_eq!(DevRole::parse(role.as_str()), Some(*role));
        }
        assert_eq!(DevRole::parse("nope"), None);
    }

    #[tokio::test]
    async fn log_pump_captures_child_lines_in_the_ring() {
        use tokio::io::AsyncWriteExt;

        let buffer = LogBuffer::new(8);
        let (mut writer, reader) = tokio::io::duplex(1024);
        pipe_logs(DevRole::Server, reader, Some(buffer.clone()));

        writer.write_all(b"hello\nerror: boom\n").await.unwrap();
        drop(writer);

        for _ in 0..100 {
            if buffer.len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }

        let lines = buffer.snapshot(8);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.line.as_str())
                .collect::<Vec<_>>(),
            ["hello", "error: boom"]
        );
        assert!(lines.iter().all(|line| line.role == "server"));
    }
}
