//! Distributed coordination primitives: leases, fencing locks, and leader election.

pub mod error;
pub mod heartbeat;
pub mod leader;
pub mod lease_token;
pub mod lock;
pub mod memory;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "redis")]
pub mod redis;

#[cfg(feature = "redis")]
pub use self::redis::{RedisDistributedLock, RedisLeaderElector};
pub use error::CoordinationError;
pub use heartbeat::{LeaseHeartbeatGuard, LeaseRenewer, run_cancellable};
pub use leader::{LeaderElector, LeaderLease};
pub use lease_token::LeaseToken;
pub use lock::{CoordinationFuture, DistributedLock, LockGuard};
pub use memory::InMemoryLeaderElector;
#[cfg(feature = "postgres")]
pub use postgres::{PostgresDistributedLock, PostgresLeaderElector};
