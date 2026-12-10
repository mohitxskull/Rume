//! `dst_cache_tag_invalidation_and_eviction`: concurrent-ish writers, tag
//! invalidations, simulated evictions and crashes mid-invalidation against the
//! real `InMemoryCacheBackend`.
//!
//! Invariant: after `invalidate_tag(tag)` completes (or is recovered by a later
//! invalidation), a value written before the invalidation is never returned.

use std::collections::BTreeMap;

use rume::cache::{CacheBackend, InMemoryCacheBackend};

use super::fault_injector::FaultInjector;

const TAGS: [&str; 3] = ["orders", "users", "media"];
const KEYS: usize = 8;

fn key_name(idx: usize) -> String {
    format!("key-{idx}")
}

/// Model of what the cache must contain: key -> (sequence, tags).
#[derive(Default)]
struct Model {
    entries: BTreeMap<String, (u64, Vec<String>)>,
    seq: u64,
}

impl Model {
    fn write(&mut self, key: String, tags: Vec<String>) {
        self.seq += 1;
        self.entries.insert(key, (self.seq, tags));
    }

    fn overwrite(&mut self, key: String) {
        self.seq += 1;
        if let Some(entry) = self.entries.get_mut(&key) {
            // A plain `set` drops the old tag memberships.
            *entry = (self.seq, Vec::new());
        }
    }

    fn evict(&mut self, key: &str) {
        self.entries.remove(key);
    }

    /// Applies an invalidation of `tag` that started when `cutoff` values were visible.
    fn invalidate(&mut self, tag: &str, cutoff: u64) {
        self.entries
            .retain(|_, (seq, tags)| !(*seq <= cutoff && tags.iter().any(|t| t == tag)));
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
    rt.block_on(async move {
        let mut faults = FaultInjector::new(seed);
        let cache = InMemoryCacheBackend::new();
        let mut model = Model::default();
        // A crash mid-invalidation leaves this tag pending; the next invalidation of
        // the same tag must still evict the pre-crash values.
        let mut pending: Option<(String, u64)> = None;

        for _ in 0..60 {
            match faults.below(4) {
                0 => {
                    let idx = faults.below(KEYS);
                    let key = key_name(idx);
                    let tag = faults.pick(&TAGS).to_string();
                    let tags = vec![tag];
                    cache
                        .set_with_tags(&key, value_of(model.seq + 1), &[tags[0].as_str()], None)
                        .await
                        .expect("set_with_tags");
                    model.write(key, tags);
                }
                1 => {
                    let idx = faults.below(KEYS);
                    let key = key_name(idx);
                    if model.entries.contains_key(&key) {
                        cache
                            .set(&key, value_of(model.seq + 1), None)
                            .await
                            .expect("overwrite");
                        model.overwrite(key);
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

            // Invariant: the cache returns exactly what the model says survived.
            for idx in 0..KEYS {
                let key = key_name(idx);
                let actual = cache.get(&key).await.expect("get");
                match (model.entries.get(&key), actual) {
                    (Some((seq, _)), Some(raw)) => assert_eq!(
                        raw,
                        value_of(*seq),
                        "seed {}: key {key} returned a stale or foreign value",
                        faults.seed()
                    ),
                    (None, None) => {}
                    (Some((seq, _)), None) => panic!(
                        "seed {}: key {key} (v{seq}) was lost without an eviction",
                        faults.seed()
                    ),
                    (None, Some(raw)) => panic!(
                        "seed {}: key {key} survived invalidation/eviction with {:?}",
                        faults.seed(),
                        String::from_utf8_lossy(&raw)
                    ),
                }
            }
        }
    });
}
