//! `dst_cache_tag_invalidation_and_eviction`: concurrent-ish writers, tag
//! invalidations, simulated evictions and crashes mid-invalidation against the
//! real `InMemoryCacheBackend`.
//!
//! Invariant: after `invalidate_tag(tag)` completes (or is recovered by a later
//! invalidation), a value written before the invalidation is never returned.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rume::cache::{CacheBackend, InMemoryCacheBackend};

use super::fault_injector::FaultInjector;

const TAGS: [&str; 3] = ["orders", "users", "media"];
const KEYS: usize = 8;

fn key_name(idx: usize) -> String {
    format!("key-{idx}")
}

/// Model of one cached value: write sequence, tag memberships and expiry.
struct ModelEntry {
    seq: u64,
    tags: Vec<String>,
    expires_at: Option<DateTime<Utc>>,
}

/// Model of what the cache must contain: key -> entry.
#[derive(Default)]
struct Model {
    entries: BTreeMap<String, ModelEntry>,
    seq: u64,
}

impl Model {
    fn write(&mut self, key: String, tags: Vec<String>, expires_at: Option<DateTime<Utc>>) {
        self.seq += 1;
        self.entries.insert(
            key,
            ModelEntry {
                seq: self.seq,
                tags,
                expires_at,
            },
        );
    }

    fn overwrite(&mut self, key: String, expires_at: Option<DateTime<Utc>>) {
        self.seq += 1;
        if let Some(entry) = self.entries.get_mut(&key) {
            // A plain `set` drops the old tag memberships.
            entry.seq = self.seq;
            entry.tags.clear();
            entry.expires_at = expires_at;
        }
    }

    fn evict(&mut self, key: &str) {
        self.entries.remove(key);
    }

    /// Applies an invalidation of `tag` that started when `cutoff` values were visible.
    fn invalidate(&mut self, tag: &str, cutoff: u64) {
        self.entries
            .retain(|_, entry| !(entry.seq <= cutoff && entry.tags.iter().any(|t| t == tag)));
    }

    /// Drops entries whose TTL elapsed at `now` (the backend expires lazily on read).
    fn expire(&mut self, now: DateTime<Utc>) {
        self.entries
            .retain(|_, entry| entry.expires_at.is_none_or(|expires_at| expires_at > now));
    }
}

fn value_of(seq: u64) -> Vec<u8> {
    format!("v{seq}").into_bytes()
}

pub fn run(seed: u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("dst runtime");
    let clock = Arc::new(rume::TestClock::frozen_at(rume::time::now()));
    rt.block_on(rume::time::scope(clock.clone(), async move {
        let mut faults = FaultInjector::new(seed);
        let cache = InMemoryCacheBackend::new().with_clock(clock.clone());
        let mut model = Model::default();
        // A crash mid-invalidation leaves this tag pending; the next invalidation of
        // the same tag must still evict the pre-crash values.
        let mut pending: Option<(String, u64)> = None;

        for _ in 0..60 {
            // TTLs are drawn per write and time advances every step, so expiry
            // interleaves with writes, invalidations and evictions.
            let ttl = match faults.below(3) {
                0 => None,
                1 => Some(Duration::from_secs(1)),
                _ => Some(Duration::from_secs(5)),
            };
            let expires_at = ttl.map(|ttl| {
                rume::time::now() + chrono::Duration::from_std(ttl).expect("ttl fits chrono")
            });
            match faults.below(4) {
                0 => {
                    let idx = faults.below(KEYS);
                    let key = key_name(idx);
                    let tag = faults.pick(&TAGS).to_string();
                    let tags = vec![tag];
                    cache
                        .set_with_tags(&key, value_of(model.seq + 1), &[tags[0].as_str()], ttl)
                        .await
                        .expect("set_with_tags");
                    model.write(key, tags, expires_at);
                }
                1 => {
                    let idx = faults.below(KEYS);
                    let key = key_name(idx);
                    if model.entries.contains_key(&key) {
                        cache
                            .set(&key, value_of(model.seq + 1), ttl)
                            .await
                            .expect("overwrite");
                        model.overwrite(key, expires_at);
                    }
                }
                2 => {
                    let tag = faults.pick(&TAGS).to_string();
                    let cutoff = model.seq;
                    // A crash mid-invalidation aborts before the model is updated.
                    if let Some((crash_tag, _)) = pending.take() {
                        // The delayed invalidation evicts everything tagged now, not only
                        // the values visible when the crashed attempt started.
                        let cutoff = model.seq;
                        cache
                            .invalidate_tag(&crash_tag)
                            .await
                            .expect("recover invalidation");
                        model.invalidate(&crash_tag, cutoff);
                    }
                    if faults.percent(20) {
                        pending = Some((tag, cutoff));
                    } else {
                        cache.invalidate_tag(&tag).await.expect("invalidate_tag");
                        model.invalidate(&tag, cutoff);
                    }
                }
                _ => {
                    if faults.should_evict() {
                        let idx = faults.below(KEYS);
                        let key = key_name(idx);
                        let _ = cache.delete(&key).await.expect("evict");
                        model.evict(&key);
                    }
                }
            }

            // Time moves every step so TTLs expire between operations.
            clock.advance(Duration::from_millis(faults.below(1_500) as u64));
            model.expire(rume::time::now());

            // Invariant: the cache returns exactly what the model says survived.
            for idx in 0..KEYS {
                let key = key_name(idx);
                let actual = cache.get(&key).await.expect("get");
                match (model.entries.get(&key), actual) {
                    (Some(entry), Some(raw)) => assert_eq!(
                        raw,
                        value_of(entry.seq),
                        "seed {}: key {key} returned a stale or foreign value",
                        faults.seed()
                    ),
                    (None, None) => {}
                    (Some(entry), None) => panic!(
                        "seed {}: key {key} (v{}) was lost without an eviction",
                        faults.seed(),
                        entry.seq
                    ),
                    (None, Some(raw)) => panic!(
                        "seed {}: key {key} survived invalidation/eviction with {:?}",
                        faults.seed(),
                        String::from_utf8_lossy(&raw)
                    ),
                }
            }
        }
    }));
}
