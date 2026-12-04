//! Injectable randomness and identifier generation.
//!
//! Production code reads randomness through [`uuid_v4`], [`next_u64`], and
//! [`fill_bytes`] instead of `Uuid::new_v4()` / `rand::rng()` directly. Tests
//! scope a deterministic [`TestRandomSource`] with [`scope`] so generated IDs
//! and tokens are reproducible.

use std::future::Future;
use std::sync::Arc;

use parking_lot::Mutex;
use uuid::Uuid;

/// A source of randomness for identifiers, nonces, and lease tokens.
pub trait RandomSource: std::fmt::Debug + Send + Sync + 'static {
    /// Returns the next 64 random bits.
    fn next_u64(&self) -> u64;

    /// Fills `dest` with random bytes.
    fn fill_bytes(&self, dest: &mut [u8]) {
        let mut written = 0;
        while written < dest.len() {
            let chunk = self.next_u64().to_le_bytes();
            let take = chunk.len().min(dest.len() - written);
            dest[written..written + take].copy_from_slice(&chunk[..take]);
            written += take;
        }
    }

    /// Returns a random UUID v4.
    fn uuid_v4(&self) -> Uuid {
        let mut bytes = [0u8; 16];
        self.fill_bytes(&mut bytes);
        // RFC 4122: version 4 in the high nibble of byte 6, variant 10 in byte 8.
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid::from_bytes(bytes)
    }
}

/// Operating-system-backed randomness (the production default).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRandomSource;

impl RandomSource for SystemRandomSource {
    fn next_u64(&self) -> u64 {
        let mut bytes = [0u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&self, dest: &mut [u8]) {
        rand::fill(dest);
    }

    fn uuid_v4(&self) -> Uuid {
        Uuid::new_v4()
    }
}

/// Deterministic, seeded randomness for tests.
///
/// Uses SplitMix64, so a given seed always yields the same sequence.
#[derive(Debug, Clone)]
pub struct TestRandomSource {
    state: Arc<Mutex<u64>>,
}

impl TestRandomSource {
    /// Creates a deterministic source from `seed`.
    pub fn seeded(seed: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(seed)),
        }
    }
}

impl RandomSource for TestRandomSource {
    fn next_u64(&self) -> u64 {
        let mut state = self.state.lock();
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

tokio::task_local! {
    static CURRENT_RANDOM_SOURCE: Arc<dyn RandomSource>;
}

/// Runs `future` with `source` installed as the task-local random source.
pub async fn scope<F>(source: Arc<dyn RandomSource>, future: F) -> F::Output
where
    F: Future,
{
    CURRENT_RANDOM_SOURCE.scope(source, future).await
}

/// The scoped random source, if one is installed in this task.
pub fn current() -> Option<Arc<dyn RandomSource>> {
    CURRENT_RANDOM_SOURCE.try_with(Arc::clone).ok()
}

/// Runs `f` against the scoped source, or a zero-allocation system source.
fn with_source<R>(f: impl FnOnce(&dyn RandomSource) -> R) -> R {
    // Why: the production fast path must not allocate an `Arc` per call. A failed
    // `try_with` means no scope is installed, so use the zero-sized system source.
    match CURRENT_RANDOM_SOURCE.try_with(Arc::clone) {
        Ok(source) => f(source.as_ref()),
        Err(_) => f(&SystemRandomSource),
    }
}

/// Returns a random UUID v4 from the scoped source (or OS entropy).
pub fn uuid_v4() -> Uuid {
    with_source(|source| source.uuid_v4())
}

/// Returns the next 64 random bits from the scoped source (or OS entropy).
pub fn next_u64() -> u64 {
    with_source(|source| source.next_u64())
}

/// Fills `dest` with random bytes from the scoped source (or OS entropy).
pub fn fill_bytes(dest: &mut [u8]) {
    with_source(|source| source.fill_bytes(dest));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn same_seed_reproduces_the_sequence_and_different_seeds_diverge() {
        let run = |seed| {
            let source = Arc::new(TestRandomSource::seeded(seed));
            scope(source, async move {
                (uuid_v4(), uuid_v4(), next_u64(), {
                    let mut bytes = [0u8; 7];
                    fill_bytes(&mut bytes);
                    bytes
                })
            })
        };

        assert_eq!(run(42).await, run(42).await);
        assert_ne!(run(42).await, run(43).await);
    }

    #[test]
    fn seeded_sources_are_reproducible_and_seed_dependent() {
        let draw = |seed| TestRandomSource::seeded(seed).uuid_v4();
        assert_eq!(draw(11), draw(11));
        assert_ne!(draw(11), draw(12));
    }

    #[test]
    fn test_source_generates_version_4_uuids() {
        let source = TestRandomSource::seeded(7);
        let id = source.uuid_v4();
        assert_eq!(id.get_version_num(), 4);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
    }

    #[test]
    fn scopes_are_isolated() {
        assert!(current().is_none());
    }
}
