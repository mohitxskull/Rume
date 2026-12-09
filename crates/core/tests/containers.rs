//! Container-backed live integration suites.

#![forbid(unsafe_code)]

#[path = "common/mod.rs"]
pub mod common;

#[path = "containers/postgres.rs"]
#[cfg(feature = "postgres")]
pub mod postgres;

#[path = "containers/model.rs"]
#[cfg(all(feature = "model", any(feature = "postgres", feature = "mysql")))]
pub mod model;

#[path = "containers/mysql.rs"]
#[cfg(feature = "mysql")]
pub mod mysql;

#[path = "containers/redis.rs"]
#[cfg(feature = "redis")]
pub mod redis;

#[path = "containers/jobs.rs"]
#[cfg(feature = "postgres")]
pub mod jobs;

#[path = "containers/job_reliability.rs"]
#[cfg(all(feature = "postgres", feature = "redis"))]
pub mod job_reliability;

#[path = "containers/pipeline.rs"]
#[cfg(feature = "postgres")]
pub mod pipeline;

#[path = "containers/crash_recovery.rs"]
#[cfg(all(feature = "postgres", feature = "redis"))]
pub mod crash_recovery;

#[path = "containers/brokers.rs"]
#[cfg(any(feature = "nats", feature = "rabbitmq"))]
pub mod brokers;

#[path = "containers/saga_conformance.rs"]
#[cfg(all(
    feature = "workflow",
    any(feature = "postgres", feature = "mysql", feature = "redis")
))]
pub mod saga_conformance;

#[path = "containers/tenant_isolation.rs"]
#[cfg(feature = "postgres")]
pub mod tenant_isolation;

#[path = "containers/milestone_d.rs"]
#[cfg(all(
    feature = "workflow",
    any(feature = "postgres", feature = "mysql", feature = "redis")
))]
pub mod milestone_d;

#[path = "containers/realtime_fanout.rs"]
#[cfg(feature = "redis")]
pub mod realtime_fanout;

#[path = "containers/storage_s3.rs"]
#[cfg(feature = "s3")]
pub mod storage_s3;

#[path = "containers/mailer_smtp.rs"]
#[cfg(feature = "mailer")]
pub mod mailer_smtp;

#[path = "containers/mariadb.rs"]
#[cfg(feature = "mysql")]
pub mod mariadb;

#[path = "containers/redis_cluster.rs"]
#[cfg(feature = "redis")]
pub mod redis_cluster;
